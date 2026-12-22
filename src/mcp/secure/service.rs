//! Volatile pairing, owner approval and authenticated provider sessions.

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use hkdf::Hkdf;
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use super::{
    channel::{self, Cipher, Handshake, Role},
    credentials::{self, NamespaceGrant, Ticket},
    wire,
};
use crate::mcp::{
    Gateway,
    registry::namespace_valid,
    transport::{Grant, ProviderIdentity, ProviderLink},
};
use crate::{daemon::AppState, net};

const PAIR_TTL: Duration = Duration::from_secs(120);
const HANDSHAKE_TTL: Duration = Duration::from_secs(15);
/// Gateway → provider notification carrying a signed namespace grant.
pub const GRANT_NOTIFICATION: &str = "notifications/mistl/namespace_grant";
const TICKET_TTL: u64 = 7 * 24 * 3600;
const MAX_PINS: usize = 32;
const MAX_SESSIONS: usize = 32;
const MAX_APPROVALS: usize = 128;
const MAX_GRANTS: usize = 128;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    seed: String,
    epoch: u64,
    revoked: HashSet<String>,
}

impl Saved {
    fn load(path: &PathBuf) -> Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => {
                let value: Self = serde_json::from_slice(&bytes)?;
                ensure!(
                    value.epoch <= 9_007_199_254_740_991
                        && value.revoked.len() <= 4096
                        && value.revoked.iter().all(|id| wire::is_id(id)),
                    "invalid MCP credential state"
                );
                Ok(value)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut seed = Zeroizing::new([0u8; 32]);
                OsRng.fill_bytes(seed.as_mut());
                let saved = Self {
                    seed: hex::encode(seed.as_ref()),
                    epoch: 1,
                    revoked: HashSet::new(),
                };
                saved.save(path)?;
                Ok(saved)
            }
            Err(e) => Err(e.into()),
        }
    }
    fn save(&self, path: &PathBuf) -> Result<()> {
        crate::statefile::write_private(path, &serde_json::to_vec(self)?)
    }
}

#[derive(Clone)]
struct Signer {
    did: String,
    sign: Arc<dyn Fn(&[u8]) -> Vec<u8> + Send + Sync>,
}

#[derive(Clone)]
struct Pin {
    did: String,
    origin: String,
    ticket_id: String,
    pair_id: String,
    expires: u64,
    last_seen: u64,
}

struct Pairing {
    id: String,
    room: String,
    code: Option<Zeroizing<String>>,
    deadline: Instant,
    active: bool,
    joined: bool,
    done: bool,
}

struct Review {
    row: Value,
    deadline: Instant,
    reply: Option<oneshot::Sender<Option<Grant>>>,
}

struct PendingReview<'a> {
    service: &'a Service,
    id: String,
    committed: bool,
}
impl Drop for PendingReview<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut state = self.service.state.lock().unwrap();
        if let Some(review) = state.reviews.get_mut(&self.id) {
            review.reply = None;
            if matches!(review.row["state"].as_str(), Some("pending" | "approved")) {
                review.row["state"] = json!("failed");
            }
        }
    }
}

#[derive(Hash, PartialEq, Eq, Clone)]
struct Key {
    room: String,
    peer: String,
    sid: String,
}
struct Inbox {
    tx: mpsc::Sender<Value>,
    closed: CancellationToken,
    /// Set only after the authenticated provider session is accepted.
    provider: Option<(String, String)>,
}

struct State {
    saved: Saved,
    pair: Option<Pairing>,
    reviews: HashMap<String, Review>,
    pins: Vec<Pin>,
    grants: HashMap<(String, String), NamespaceGrant>,
    // Last verified catalog summaries, bounded by the same keys as grants.
    catalogs: HashMap<(String, String), Vec<Value>>,
    sessions: HashMap<Key, Inbox>,
    namespaces: HashMap<String, Key>,
    attempts: VecDeque<Instant>,
}

#[async_trait]
trait Sink: Send + Sync {
    async fn direct(&self, room: &str, peer: &str, bytes: Vec<u8>) -> Result<()>;
}
struct NetSink;
#[async_trait]
impl Sink for NetSink {
    async fn direct(&self, room: &str, peer: &str, bytes: Vec<u8>) -> Result<()> {
        net::send_direct_wait(room, peer, bytes).await
    }
}

pub(crate) struct Service {
    path: PathBuf,
    state: Mutex<State>,
    signer: Signer,
    private: Zeroizing<[u8; 32]>,
    room: String,
    boot: String,
    instance: String,
    node: String,
    budget: Arc<wire::Budget>,
    gateway: Arc<Gateway>,
}

impl Service {
    fn new(
        path: PathBuf,
        signer: Signer,
        instance: String,
        node: String,
        gateway: Arc<Gateway>,
    ) -> Result<Arc<Self>> {
        let saved = Saved::load(&path)?;
        let seed = Zeroizing::new(hex::decode(&saved.seed)?);
        ensure!(seed.len() == 32, "invalid MCP room seed");
        let hk = Hkdf::<Sha256>::new(Some(b"mist-mcp/gateway/v1"), &seed);
        let mut private = Zeroizing::new([0u8; 32]);
        hk.expand(b"noise-static", private.as_mut())
            .map_err(|_| anyhow::anyhow!("key derivation failed"))?;
        let mut room_hash = Sha256::new();
        room_hash.update(b"mist-mcp/v1/room|");
        room_hash.update(&seed);
        let room = &room_hash.finalize()[..16];
        Ok(Arc::new(Self {
            path,
            signer,
            private,
            room: format!("mcp-v1-{}", hex::encode(room)),
            boot: wire::id(),
            instance,
            node,
            budget: Arc::default(),
            gateway,
            state: Mutex::new(State {
                saved,
                pair: None,
                reviews: HashMap::new(),
                pins: Vec::new(),
                grants: HashMap::new(),
                catalogs: HashMap::new(),
                sessions: HashMap::new(),
                namespaces: HashMap::new(),
                attempts: VecDeque::new(),
            }),
        }))
    }
    fn hello(&self) -> Vec<u8> {
        wire::canonical(&json!({"v":1,"type":"mcp.hello","gatewayDid":self.signer.did,"instance":self.instance,"bootNonce":self.boot,"mcpVersions":["2025-11-25"],"limits":wire::limits()})).expect("hello serialization")
    }
    fn new_pair(&self) -> Result<Value> {
        let mut s = self.state.lock().unwrap();
        ensure!(s.pair.is_none(), "pairing already in progress");
        Self::make_review_capacity(&mut s)?;
        ensure!(s.pins.len() < MAX_PINS, "paired provider limit reached");
        let id = wire::id();
        let code = Zeroizing::new(channel::generate_code());
        let room = channel::pairing_room(&code)?;
        let deadline = Instant::now() + PAIR_TTL;
        let row = json!({"id":id,"phase":"origin","state":"waiting","expires_in":120});
        s.reviews.insert(
            id.clone(),
            Review {
                row,
                deadline,
                reply: None,
            },
        );
        let result = json!({"id":id,"code":*code,"expires_in":120});
        s.pair = Some(Pairing {
            id,
            room,
            code: Some(code),
            deadline,
            active: false,
            joined: false,
            done: false,
        });
        Ok(result)
    }
    fn make_review_capacity(s: &mut State) -> Result<()> {
        if s.reviews.len() >= MAX_APPROVALS {
            s.reviews
                .retain(|_, r| r.row["state"] == "waiting" || r.row["state"] == "pending");
        }
        ensure!(s.reviews.len() < MAX_APPROVALS, "approval limit reached");
        Ok(())
    }
    fn statuses(&self) -> Value {
        let s = self.state.lock().unwrap();
        let mut rows: Vec<_> = s
            .reviews
            .values()
            .map(|r| {
                let mut row = r.row.clone();
                row["expires_in"] = json!(
                    r.deadline
                        .saturating_duration_since(Instant::now())
                        .as_secs()
                );
                row
            })
            .collect();
        rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        json!(rows)
    }
    /// Pairing tickets and published catalogs are different lifetimes. Keep
    /// this inventory independent of the bounded, disposable review history.
    fn provider_status(&self) -> Value {
        let s = self.state.lock().unwrap();
        let published = self.gateway.providers();
        let now = credentials::now();
        let mut rows = Vec::new();
        for pin in s
            .pins
            .iter()
            .filter(|p| p.expires > now && !s.saved.revoked.contains(&p.ticket_id))
        {
            let live: HashSet<_> = s
                .sessions
                .values()
                .filter(|inbox| !inbox.closed.is_cancelled())
                .filter_map(|inbox| inbox.provider.as_ref())
                .filter(|(id, _)| id == &pin.ticket_id)
                .map(|(_, ns)| ns.as_str())
                .collect();
            let mut namespaces: HashSet<_> = s
                .catalogs
                .keys()
                .filter(|(id, _)| id == &pin.ticket_id)
                .map(|(_, ns)| ns.as_str())
                .collect();
            namespaces.extend(live.iter().copied());
            let row = |namespace: Option<&str>| {
                let connected = namespace.is_some_and(|ns| live.contains(ns));
                let ready =
                    connected
                        && published.as_array().unwrap().iter().any(|p| {
                            p["namespace"].as_str() == namespace && p["origin"] == pin.origin
                        });
                let catalog = namespace
                    .and_then(|ns| s.catalogs.get(&(pin.ticket_id.clone(), ns.to_owned())));
                let mut tools = catalog.cloned().unwrap_or_default();
                for tool in &mut tools {
                    tool["available"] = json!(ready && tool["allowed"] == true);
                }
                json!({
                    "namespace": namespace,
                    "origin": pin.origin,
                    "connected": connected,
                    "catalog_ready": ready,
                    "catalog_known": catalog.is_some(),
                    "last_seen": pin.last_seen,
                    "tools": tools,
                })
            };
            if namespaces.is_empty() {
                rows.push(row(None));
            } else {
                rows.extend(namespaces.into_iter().map(|ns| row(Some(ns))));
            }
        }
        rows.sort_by(|a, b| {
            a["namespace"]
                .as_str()
                .cmp(&b["namespace"].as_str())
                .then_with(|| a["origin"].as_str().cmp(&b["origin"].as_str()))
                .then_with(|| a["last_seen"].as_u64().cmp(&b["last_seen"].as_u64()))
        });
        json!(rows)
    }

    fn mark_seen(&self, ticket_id: &str) {
        if let Some(pin) = self
            .state
            .lock()
            .unwrap()
            .pins
            .iter_mut()
            .find(|p| p.ticket_id == ticket_id)
        {
            pin.last_seen = credentials::now();
        }
    }
    fn decide(&self, id: &str, grant: Option<Grant>) -> Result<Value> {
        let mut s = self.state.lock().unwrap();
        let review = s.reviews.get_mut(id).context("unknown approval id")?;
        ensure!(
            review.row["state"] == "pending" && Instant::now() < review.deadline,
            "approval no longer pending"
        );
        let reply = review.reply.take().context("approval no longer pending")?;
        reply
            .send(grant)
            .map_err(|_| anyhow::anyhow!("provider disconnected"))?;
        review.row["state"] = json!(if grant.is_some() {
            "approved"
        } else {
            "rejected"
        });
        Ok(review.row.clone())
    }
    fn revoke_all(&self) -> Result<Value> {
        let mut s = self.state.lock().unwrap();
        let next = s
            .saved
            .epoch
            .checked_add(1)
            .filter(|e| *e <= 9_007_199_254_740_991)
            .context("credential epoch exhausted")?;
        let saved = Saved {
            seed: s.saved.seed.clone(),
            epoch: next,
            revoked: HashSet::new(),
        };
        saved.save(&self.path)?;
        s.saved = saved;
        s.pins.clear();
        s.grants.clear();
        s.catalogs.clear();
        for inbox in s.sessions.values() {
            inbox.closed.cancel();
        }
        if let Some(pair) = s.pair.as_mut() {
            pair.done = true;
            pair.code = None;
        }
        for review in s.reviews.values_mut() {
            if matches!(
                review.row["state"].as_str(),
                Some("pending" | "waiting" | "approved" | "paired")
            ) {
                review.reply = None;
                review.row["state"] = json!("revoked");
            }
        }
        Ok(json!({"epoch":next}))
    }
    fn finish_pair(&self, id: &str, success: bool) {
        let mut s = self.state.lock().unwrap();
        if let Some(pair) = s.pair.as_mut().filter(|p| p.id == id) {
            pair.done = true;
            pair.code = None;
        }
        if let Some(review) = s.reviews.get_mut(id) {
            review.reply = None;
            if success && review.row["state"] != "revoked" {
                review.row["state"] = json!("paired");
            } else if matches!(
                review.row["state"].as_str(),
                Some("waiting" | "pending" | "approved")
            ) {
                review.row["state"] = json!("failed");
            }
        }
    }
    fn disconnect(&self, room: &str, peer: &str) {
        let s = self.state.lock().unwrap();
        for (key, inbox) in &s.sessions {
            if key.room == room && key.peer == peer {
                inbox.closed.cancel();
            }
        }
    }
    fn sweep(&self) -> Option<String> {
        let mut s = self.state.lock().unwrap();
        let now = Instant::now();
        let unix = credentials::now();
        s.pins.retain(|p| unix < p.expires);
        let valid: HashSet<_> = s.pins.iter().map(|p| p.ticket_id.clone()).collect();
        s.grants.retain(|(id, _), _| valid.contains(id));
        s.catalogs.retain(|(id, _), _| valid.contains(id));
        for review in s.reviews.values_mut() {
            if now >= review.deadline
                && matches!(review.row["state"].as_str(), Some("waiting" | "pending"))
            {
                review.row["state"] = json!("expired");
                review.reply = None;
            }
        }
        if s.pair
            .as_ref()
            .is_some_and(|p| p.joined && (p.done || now >= p.deadline))
        {
            let pair = s.pair.take().unwrap();
            for (k, inbox) in &s.sessions {
                if k.room == pair.room {
                    inbox.closed.cancel();
                }
            }
            return Some(pair.room);
        }
        None
    }

    fn route(
        self: &Arc<Self>,
        handle: &tokio::runtime::Handle,
        room: &str,
        peer: &str,
        raw: &[u8],
        sink: Arc<dyn Sink>,
    ) {
        if self.gateway.shutdown_token().is_cancelled()
            || peer.is_empty()
            || peer.len() > 512
            || peer == self.node
            || raw.len() > wire::MAX_FRAME
        {
            return;
        }
        // Do not parse traffic in unrelated rooms.
        let mut s = self.state.lock().unwrap();
        let pair_room = s
            .pair
            .as_ref()
            .is_some_and(|p| p.room == room && !p.done && Instant::now() < p.deadline);
        if room != self.room && !pair_room {
            return;
        }
        let Ok(v) = wire::parse(raw) else {
            return;
        };
        let Some(sid) = v["sid"].as_str().filter(|id| wire::is_id(id)) else {
            return;
        };
        let key = Key {
            room: room.into(),
            peer: peer.into(),
            sid: sid.into(),
        };
        if let Some(inbox) = s.sessions.get(&key) {
            if (v["type"] != "mcp.frame" && raw.len() > wire::MAX_CONTROL)
                || inbox.tx.try_send(v).is_err()
            {
                inbox.closed.cancel();
            }
            return;
        }
        let pairing = pair_room && v["type"] == "mcp.pair.challenge";
        if !pairing && !(room == self.room && v["type"] == "mcp.auth.challenge") {
            return;
        }
        if raw.len() > wire::MAX_CONTROL
            || s.sessions.len() >= MAX_SESSIONS
            || s.sessions
                .keys()
                .filter(|k| k.room == room && k.peer == peer)
                .count()
                >= 4
        {
            return;
        }
        // A global bound on new handshakes also bounds KK pin selection work.
        let now = Instant::now();
        while s
            .attempts
            .front()
            .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(1))
        {
            s.attempts.pop_front();
        }
        if s.attempts.len() >= 4 {
            return;
        }
        s.attempts.push_back(now);
        let pair_id = if pairing {
            let Some(p) = s.pair.as_mut().filter(|p| !p.active && p.code.is_some()) else {
                return;
            };
            p.active = true;
            Some(p.id.clone())
        } else {
            None
        };
        let (tx, rx) = mpsc::channel(64);
        let closed = self.gateway.shutdown_token().child_token();
        s.sessions.insert(
            key.clone(),
            Inbox {
                tx,
                closed: closed.clone(),
                provider: None,
            },
        );
        drop(s);
        let service = self.clone();
        handle.spawn(async move {
            let mut io = Exchange {
                key: key.clone(),
                rx,
                sink,
                closed: closed.clone(),
            };
            if let Some(id) = pair_id {
                let ok = service.pair(&mut io, v, &id).await.is_ok();
                service.finish_pair(&id, ok);
            } else {
                let _ = service.authenticate(&mut io, v).await;
            }
            closed.cancel();
            let mut s = service.state.lock().unwrap();
            s.sessions.remove(&key);
            s.namespaces.retain(|_, owner| owner != &key);
        });
    }

    async fn pair(&self, io: &mut Exchange, first: Value, id: &str) -> Result<()> {
        let epoch = self.state.lock().unwrap().saved.epoch;
        let (mut cipher, did, static_key, origin) = tokio::time::timeout(HANDSHAKE_TTL, async {
            let psk = {
                let s = self.state.lock().unwrap();
                channel::psk(
                    s.pair
                        .as_ref()
                        .and_then(|p| p.code.as_deref())
                        .context("pairing expired")?,
                )?
            };
            let prologue = channel::prologue(&io.key.room, &io.key.peer, &self.node)?;
            let mut hs = Handshake::pair(Role::Responder, &prologue, &self.private, &psk)?;
            drop(psk);
            hs.read(&wire::control_data(
                &first,
                "mcp.pair.challenge",
                &io.key.sid,
            )?)?;
            io.send_data("mcp.pair.proof", &hs.write()?).await?;
            let msg = io.receive("mcp.pair.proof").await?;
            // The code is consumed before processing message three.
            {
                let mut s = self.state.lock().unwrap();
                let p = s
                    .pair
                    .as_mut()
                    .filter(|p| p.id == id && !p.done && Instant::now() < p.deadline)
                    .context("pairing expired")?;
                ensure!(p.code.take().is_some(), "pairing code already consumed");
            }
            hs.read(&msg)?;
            let mut binding = hs.finish()?;
            binding.accept(&io.receive("mcp.pair.proof").await?, None)?;
            io.send_data(
                "mcp.pair.proof",
                &binding.local(&self.signer.did, |b| (self.signer.sign)(b))?,
            )
            .await?;
            let (mut cipher, did, static_key) = binding.finish()?;
            let body = io.open(&mut cipher, "mcp.pair.grant").await?;
            let origin = body["origin"]
                .as_str()
                .filter(|v| credentials::origin_valid(v))
                .context("invalid origin")?;
            ensure!(
                wire::exact_keys(&body, &["origin"]),
                "invalid pairing request"
            );
            Ok::<_, anyhow::Error>((cipher, did, static_key, origin.to_owned()))
        })
        .await??;
        let (tx, rx) = oneshot::channel();
        let deadline = {
            let mut s = self.state.lock().unwrap();
            let p = s
                .pair
                .as_ref()
                .filter(|p| p.id == id && !p.done)
                .context("pairing expired")?;
            let deadline = p.deadline;
            let review = s.reviews.get_mut(id).context("approval missing")?;
            review.row = json!({"id":id,"phase":"origin","state":"pending","origin":origin,"did":did,"fingerprint":hex::encode(Sha256::digest(crate::identity::pubkey_from_did(&did)?))});
            review.reply = Some(tx);
            deadline
        };
        ensure!(
            wait_approval(rx, deadline, &io.closed).await?.is_some(),
            "pairing rejected"
        );
        let ticket = {
            let mut s = self.state.lock().unwrap();
            ensure!(
                s.saved.epoch == epoch
                    && s.pins.len() < MAX_PINS
                    && Instant::now() < deadline
                    && !io.closed.is_cancelled(),
                "pairing expired"
            );
            let now = credentials::now();
            let ctx = credentials::Context {
                issuer: &self.signer.did,
                audience: &did,
                origin: &origin,
                instance: &self.instance,
                epoch,
                now,
                revoked: &s.saved.revoked,
                noise_key: None,
            };
            let ticket = Ticket::issue(&ctx, now + TICKET_TTL, &static_key, |b| {
                (self.signer.sign)(b)
            })?;
            s.pins.push(Pin {
                did,
                origin,
                ticket_id: ticket.id.clone(),
                pair_id: id.into(),
                expires: ticket.exp,
                last_seen: now,
            });
            ticket
        };
        let result = io
            .send_control(
                &mut cipher,
                "mcp.pair.grant",
                json!({"room":self.room,"ticket":ticket}),
            )
            .await;
        if result.is_err() {
            self.state
                .lock()
                .unwrap()
                .pins
                .retain(|p| p.ticket_id != ticket.id);
        }
        result
    }

    async fn authenticate(self: &Arc<Self>, io: &mut Exchange, first: Value) -> Result<()> {
        let (mut cipher, ticket, pin, namespace) = tokio::time::timeout(HANDSHAKE_TTL, async {
            let prologue = channel::prologue(&io.key.room, &io.key.peer, &self.node)?;
            let first = wire::control_data(&first, "mcp.auth.challenge", &io.key.sid)?;
            // IK: the provider pinned this gateway's static key at pairing; the
            // gateway learns the provider key here and authorizes it only via
            // the signed ticket below. Nothing about the provider is stored.
            let mut hs = Handshake::reconnect(Role::Responder, &prologue, &self.private, None)?;
            hs.read(&first).context("authentication failed")?;
            io.send_data("mcp.auth.proof", &hs.write()?).await?;
            let mut binding = hs.finish()?;
            binding.accept(&io.receive("mcp.auth.proof").await?, None)?;
            io.send_data(
                "mcp.auth.proof",
                &binding.local(&self.signer.did, |b| (self.signer.sign)(b))?,
            )
            .await?;
            let (mut cipher, did, static_key) = binding.finish()?;
            let body = io.open(&mut cipher, "mcp.auth.grant").await?;
            let base = ["ticket", "namespace", "title", "bootNonce", "limits"];
            let with_grant = [
                "ticket",
                "namespace",
                "title",
                "bootNonce",
                "limits",
                "grant",
            ];
            ensure!(
                (wire::exact_keys(&body, &base) || wire::exact_keys(&body, &with_grant))
                    && body["bootNonce"] == self.boot
                    && body["limits"] == wire::limits(),
                "invalid auth context"
            );
            ensure!(
                body["title"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty() && s.encode_utf16().count() <= 256),
                "invalid title"
            );
            let namespace = body["namespace"]
                .as_str()
                .filter(|n| namespace_valid(n))
                .context("invalid namespace")?
                .to_owned();
            let ticket: Ticket = serde_json::from_value(body["ticket"].clone())?;
            ensure!(ticket.aud == did, "authentication failed");
            let pin = {
                let mut s = self.state.lock().unwrap();
                ticket
                    .verify(&credentials::Context {
                        issuer: &self.signer.did,
                        audience: &did,
                        origin: &ticket.origin,
                        instance: &self.instance,
                        epoch: s.saved.epoch,
                        now: credentials::now(),
                        revoked: &s.saved.revoked,
                        noise_key: Some(&static_key),
                    })
                    .context("authentication failed")?;
                // Session record rebuilt from the verified ticket (RAM only).
                let mut pin = Pin {
                    did: did.clone(),
                    origin: ticket.origin.clone(),
                    ticket_id: ticket.id.clone(),
                    pair_id: ticket.id.clone(),
                    expires: ticket.exp,
                    last_seen: credentials::now(),
                };
                if let Some(existing) = s.pins.iter_mut().find(|p| p.ticket_id == ticket.id) {
                    existing.last_seen = pin.last_seen;
                    // `mistl mcp pair` waits for its own pairing id, so the
                    // namespace review of this session must carry it.
                    pin.pair_id = existing.pair_id.clone();
                } else {
                    ensure!(s.pins.len() < MAX_PINS, "paired provider limit reached");
                    s.pins.push(pin.clone());
                }
                pin
            };
            self.check_ticket(&ticket, &pin)?;
            let presented = match body.get("grant") {
                Some(v) => Some(
                    serde_json::from_value::<NamespaceGrant>(v.clone())
                        .context("invalid namespace grant")?,
                ),
                None => None,
            };
            {
                let mut s = self.state.lock().unwrap();
                ensure!(
                    !io.closed.is_cancelled() && !s.namespaces.contains_key(&namespace),
                    "namespace already connected"
                );
                // A presented grant is only a candidate: authorize_catalog
                // verifies its signature, ticket and catalog digest before use.
                if let Some(grant) = presented {
                    let key = (ticket.id.clone(), namespace.clone());
                    if s.grants.len() < MAX_GRANTS || s.grants.contains_key(&key) {
                        s.grants.insert(key, grant);
                    }
                }
                s.namespaces.insert(namespace.clone(), io.key.clone());
            }
            io.send_control(
                &mut cipher,
                "mcp.auth.accept",
                json!({"namespace":namespace,"bootNonce":self.boot,"limits":wire::limits()}),
            )
            .await?;
            if let Some(inbox) = self.state.lock().unwrap().sessions.get_mut(&io.key) {
                inbox.provider = Some((ticket.id.clone(), namespace.clone()));
            }
            Ok::<_, anyhow::Error>((cipher, ticket, pin, namespace))
        })
        .await??;
        let (tx, rx) = mpsc::channel(8);
        let (outgoing, out) = mpsc::channel(8);
        let identity = ProviderIdentity {
            origin: pin.origin.clone(),
            leaf_did: pin.did.clone(),
            namespace,
            granted: Grant::default(),
        };
        let link = Arc::new(Link {
            service: self.clone(),
            ticket,
            pin,
            identity,
            closed: io.closed.clone(),
            outgoing,
            incoming: AsyncMutex::new(rx),
        });
        let gateway = self.gateway.clone();
        let register = link.clone();
        let closed = io.closed.clone();
        tokio::spawn(async move {
            if gateway.register(register).await.is_err() {
                closed.cancel();
            }
        });
        let mut reassembly = wire::Reassembler::new(self.budget.clone());
        let mut outgoing = out;
        let mut last_received = Instant::now();
        let mut sent = 0usize;
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = io.closed.cancelled() => break,
                _ = tick.tick() => {
                    ensure!(!reassembly.expired() && last_received.elapsed() < Duration::from_secs(45),"session expired");
                    self.check_ticket(&link.ticket,&link.pin)?;
                }
                message = outgoing.recv() => {
                    let Some(message) = message else { break; };
                    self.check_ticket(&link.ticket,&link.pin)?;
                    sent += 1; ensure!(sent <= 4096,"message ledger exhausted");
                    for frame in wire::split(&mut cipher,&io.key.sid,&message)? {
                        ensure!(credentials::now() < link.ticket.exp && !io.closed.is_cancelled(),"session expired");
                        io.send(frame).await?;
                    }
                }
                record = io.rx.recv() => {
                    let Some(record) = record else { break; };
                    self.check_ticket(&link.ticket,&link.pin)?;
                    if record["type"] == "mcp.close" {
                        let body = wire::open_control(&mut cipher,"mcp.close",&io.key.sid,&record)?;
                        ensure!(wire::exact_keys(&body,&[]),"invalid close"); break;
                    }
                    if let Some(message) = reassembly.accept(&mut cipher,&io.key.sid,record)? {
                        self.mark_seen(&link.ticket.id);
                        last_received = Instant::now(); tx.try_send(message).map_err(|_| anyhow::anyhow!("provider inbox full"))?;
                    }
                }
            }
        }
        // A clean local cancellation (e.g. owner revocation or rejection)
        // may notify the peer. Do not send after transport failure or after
        // the daemon's external network gate has closed.
        if io.closed.is_cancelled()
            && !self.gateway.shutdown_token().is_cancelled()
            && !cipher.is_closed()
        {
            if let Ok(close) = wire::seal_control(&mut cipher, "mcp.close", &io.key.sid, json!({}))
            {
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    io.sink.direct(&io.key.room, &io.key.peer, close),
                )
                .await;
            }
        }
        Ok(())
    }

    fn check_ticket(&self, ticket: &Ticket, pin: &Pin) -> Result<()> {
        let s = self.state.lock().unwrap();
        ensure!(
            ticket.id == pin.ticket_id && s.pins.iter().any(|p| p.ticket_id == pin.ticket_id),
            "ticket revoked"
        );
        ticket.verify(&credentials::Context {
            issuer: &self.signer.did,
            audience: &pin.did,
            origin: &pin.origin,
            instance: &self.instance,
            epoch: s.saved.epoch,
            now: credentials::now(),
            revoked: &s.saved.revoked,
            noise_key: None,
        })
    }
}

async fn wait_approval(
    rx: oneshot::Receiver<Option<Grant>>,
    deadline: Instant,
    closed: &CancellationToken,
) -> Result<Option<Grant>> {
    tokio::select! {
        _ = closed.cancelled() => bail!("provider disconnected"),
        reply = tokio::time::timeout_at(deadline.into(),rx) => Ok(reply??),
    }
}

struct Exchange {
    key: Key,
    rx: mpsc::Receiver<Value>,
    sink: Arc<dyn Sink>,
    closed: CancellationToken,
}
impl Exchange {
    async fn send(&self, raw: Vec<u8>) -> Result<()> {
        tokio::select! { biased; _ = self.closed.cancelled() => bail!("provider disconnected"), result = self.sink.direct(&self.key.room,&self.key.peer,raw) => result }
    }
    async fn send_data(&self, kind: &str, data: &[u8]) -> Result<()> {
        self.send(wire::control(kind, &self.key.sid, data)?).await
    }
    async fn next(&mut self) -> Result<Value> {
        tokio::select! { _ = self.closed.cancelled() => bail!("provider disconnected"), v = self.rx.recv() => v.context("provider disconnected") }
    }
    async fn receive(&mut self, kind: &str) -> Result<Vec<u8>> {
        let record = self.next().await?;
        wire::control_data(&record, kind, &self.key.sid)
    }
    async fn open(&mut self, cipher: &mut Cipher, kind: &str) -> Result<Value> {
        let record = self.next().await?;
        wire::open_control(cipher, kind, &self.key.sid, &record)
    }
    async fn send_control(&self, cipher: &mut Cipher, kind: &str, body: Value) -> Result<()> {
        self.send(wire::seal_control(cipher, kind, &self.key.sid, body)?)
            .await
    }
}

struct Link {
    service: Arc<Service>,
    pin: Pin,
    ticket: Ticket,
    identity: ProviderIdentity,
    closed: CancellationToken,
    outgoing: mpsc::Sender<Value>,
    incoming: AsyncMutex<mpsc::Receiver<Value>>,
}
impl Link {
    fn catalog_summary(tools: &[Value], grant: Grant) -> Vec<Value> {
        let mut rows: Vec<_> = tools
            .iter()
            .map(|tool| {
                use crate::mcp::policy::{self, Risk};
                let risk = policy::risk(tool);
                json!({
                    "name": tool["name"],
                    "risk": match risk {
                        Risk::Read => "read",
                        Risk::Write => "write",
                        Risk::Destructive => "destructive",
                    },
                    "allowed": policy::allowed(grant, risk),
                })
            })
            .collect();
        rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        rows
    }

    fn context<'a>(&'a self, state: &'a State) -> credentials::Context<'a> {
        credentials::Context {
            issuer: &self.service.signer.did,
            audience: &self.pin.did,
            origin: &self.pin.origin,
            instance: &self.service.instance,
            epoch: state.saved.epoch,
            now: credentials::now(),
            revoked: &state.saved.revoked,
            noise_key: None,
        }
    }
}
impl Drop for Link {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

#[async_trait]
impl ProviderLink for Link {
    fn identity(&self) -> &ProviderIdentity {
        &self.identity
    }
    fn closed(&self) -> CancellationToken {
        self.closed.clone()
    }
    fn validate_catalog(&self, tools: &[Value]) -> Result<()> {
        let digest = credentials::catalog_digest(tools)?;
        let s = self.service.state.lock().unwrap();
        s.grants
            .get(&(self.ticket.id.clone(), self.identity.namespace.clone()))
            .context("catalog not approved")?
            .verify(
                &self.ticket,
                &self.identity.namespace,
                &digest,
                &self.context(&s),
            )?;
        Ok(())
    }
    async fn authorize_catalog(&self, tools: &[Value]) -> Result<Grant> {
        self.service.check_ticket(&self.ticket, &self.pin)?;
        let digest = credentials::catalog_digest(tools)?;
        let key = (self.ticket.id.clone(), self.identity.namespace.clone());
        let (tx, rx) = oneshot::channel();
        let id = wire::id();
        let deadline = Instant::now() + PAIR_TTL;
        {
            let mut s = self.service.state.lock().unwrap();
            if let Some(grant) = s.grants.get(&key).and_then(|g| {
                g.verify(
                    &self.ticket,
                    &self.identity.namespace,
                    &digest,
                    &self.context(&s),
                )
                .ok()
            }) {
                s.catalogs
                    .insert(key.clone(), Self::catalog_summary(tools, grant));
                return Ok(grant);
            }
            Service::make_review_capacity(&mut s)?;
            ensure!(
                s.grants.len() < MAX_GRANTS || s.grants.contains_key(&key),
                "namespace approval limit reached"
            );
            let tools: Vec<_> = tools.iter().map(|t| json!({"name":t["name"],"risk":match crate::mcp::policy::risk(t) { crate::mcp::policy::Risk::Read => "read", crate::mcp::policy::Risk::Write => "write", crate::mcp::policy::Risk::Destructive => "destructive" }})).collect();
            let row = json!({"id":id,"pair_id":self.pin.pair_id,"phase":"namespace","state":"pending","origin":self.pin.origin,"did":self.pin.did,"namespace":self.identity.namespace,"fingerprint":hex::encode(Sha256::digest(crate::identity::pubkey_from_did(&self.pin.did)?)),"catalog_digest":digest,"tools":tools});
            s.reviews.insert(
                id.clone(),
                Review {
                    row,
                    deadline,
                    reply: Some(tx),
                },
            );
        }
        let mut cleanup = PendingReview {
            service: &self.service,
            id: id.clone(),
            committed: false,
        };
        let result = wait_approval(rx, deadline, &self.closed).await;
        let mut s = self.service.state.lock().unwrap();
        if let Some(r) = s.reviews.get_mut(&id) {
            r.reply = None;
            if r.row["state"] == "pending" {
                r.row["state"] = json!("failed");
            }
        }
        let grant = result?.context("namespace rejected")?;
        ensure!(
            !self.closed.is_cancelled()
                && s.saved.epoch == self.ticket.epoch
                && credentials::now() < self.ticket.exp,
            "approval expired"
        );
        let signed = NamespaceGrant::issue(
            &self.ticket,
            &self.identity.namespace,
            &digest,
            grant,
            &self.context(&s),
            |b| (self.service.signer.sign)(b),
        )?;
        let carriage = json!({
            "jsonrpc": "2.0",
            "method": GRANT_NOTIFICATION,
            "params": { "namespace": self.identity.namespace, "grant": signed },
        });
        s.grants.insert(key.clone(), signed);
        s.catalogs.insert(key, Self::catalog_summary(tools, grant));
        cleanup.committed = true;
        drop(s);
        // Best effort: the provider stores it and presents it on reconnect.
        let _ = self.outgoing.try_send(carriage);
        Ok(grant)
    }
    async fn send(&self, message: Value) -> Result<()> {
        tokio::select! { _ = self.closed.cancelled() => bail!("provider disconnected"), result = self.outgoing.send(message) => { result?; Ok(()) } }
    }
    async fn recv(&self) -> Result<Option<Value>> {
        let mut rx = self.incoming.lock().await;
        tokio::select! { _ = self.closed.cancelled() => Ok(None), message = rx.recv() => Ok(message) }
    }
}

async fn service(state: &Arc<AppState>) -> Result<Arc<Service>> {
    Ok(state.mcp_transport.get_or_try_init(|| async {
        let identity = crate::identity::current(state).await?;
        let node = identity.node_id();
        let signer = Signer { did:identity.did().to_owned(),sign:Arc::new(move |b| identity.sign(b)) };
        let service = Service::new(crate::config::data_dir()?.join("mcp-state.json"),signer,crate::runtime::context().instance.clone(),node,state.mcp.clone())?;
        if state.network.permitted() {
            let handle = tokio::runtime::Handle::current();
            let weak = Arc::downgrade(&service);
            let (peers,mut joined) = mpsc::channel::<(String,String)>(32);
            net::ensure_started(state,net::RoomUse::Mcp,service.room.clone()).await?;
            net::register_room_handler(move |event,room,from,data| {
                let Some(service) = weak.upgrade() else { return; };
                if event == net::EVENT_RAW { service.route(&handle,room,from,data,Arc::new(NetSink)); }
                else if event == net::EVENT_PEER_DISCONNECTED { service.disconnect(room,from); }
                else if event == net::EVENT_PEER_CONNECTED { let _ = peers.try_send((room.into(),from.into())); }
            });
            let task = service.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(2));
                let stop = task.gateway.shutdown_token();
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => break,
                        _ = tick.tick() => {
                            if let Some(room) = task.sweep() { let _ = net::leave_room(net::RoomUse::Mcp,&room).await; }
                            let pair_room = task.state.lock().unwrap().pair.as_ref().filter(|p| p.joined && !p.done).map(|p| p.room.clone());
                            let _ = net::send_broadcast(&task.room,task.hello()).await;
                            if let Some(room) = pair_room { let _ = net::send_broadcast(&room,task.hello()).await; }
                        }
                        Some((room,peer)) = joined.recv() => {
                            let relevant = room == task.room || task.state.lock().unwrap().pair.as_ref().is_some_and(|p| p.room == room && !p.done);
                            if relevant { let _ = net::send_direct(&room,&peer,task.hello()).await; }
                        }
                    }
                }
                let room = task.state.lock().unwrap().pair.take().filter(|p| p.joined).map(|p| p.room);
                if let Some(room) = room { let _ = net::leave_room(net::RoomUse::Mcp,&room).await; }
                let _ = net::leave_room(net::RoomUse::Mcp,&task.room).await;
            });
        }
        Ok::<_,anyhow::Error>(service)
    }).await?.clone())
}

pub(crate) fn spawn_background(state: Arc<AppState>) {
    tokio::spawn(async move {
        if service(&state).await.is_err() {
            tracing::warn!("MCP provider transport unavailable");
        }
    });
}

fn grant(args: &Value) -> Result<Grant> {
    let value = args.get("grant");
    let Some(v) = value else {
        return Ok(Grant {
            read: true,
            ..Grant::default()
        });
    };
    ensure!(
        v.is_object()
            && v.as_object().unwrap().iter().all(|(k, v)| matches!(
                k.as_str(),
                "read" | "write" | "destructive"
            ) && v.is_boolean()),
        "invalid grant"
    );
    let grant = Grant {
        read: v["read"].as_bool().unwrap_or(true),
        write: v["write"].as_bool().unwrap_or(false),
        destructive: v["destructive"].as_bool().unwrap_or(false),
    };
    ensure!(grant.read || grant.write, "empty grant");
    ensure!(
        !grant.destructive || grant.write,
        "destructive grant requires write"
    );
    Ok(grant)
}

pub(crate) async fn command(cmd: &str, args: Value, state: &Arc<AppState>) -> Result<Value> {
    if cmd == "mcp.pair.start" {
        state.network.require_online()?;
    }
    let service = service(state).await?;
    match cmd {
        "mcp.pair.start" => {
            let result = service.new_pair()?;
            let room = service
                .state
                .lock()
                .unwrap()
                .pair
                .as_ref()
                .unwrap()
                .room
                .clone();
            if let Err(e) = net::ensure_started(state, net::RoomUse::Mcp, room.clone()).await {
                service.finish_pair(result["id"].as_str().unwrap(), false);
                service.state.lock().unwrap().pair = None;
                return Err(e);
            }
            if let Some(pair) = service.state.lock().unwrap().pair.as_mut() {
                pair.joined = true;
            }
            let _ = net::send_broadcast(&room, service.hello()).await;
            Ok(result)
        }
        "mcp.pair.status" => Ok(service.statuses()),
        "mcp.status" => Ok(service.provider_status()),
        "mcp.pair.approve" | "mcp.pair.reject" => {
            let id = args["id"]
                .as_str()
                .filter(|id| wire::is_id(id))
                .context("invalid approval id")?;
            service.decide(
                id,
                if cmd == "mcp.pair.approve" {
                    Some(grant(&args)?)
                } else {
                    None
                },
            )
        }
        "mcp.revoke_all" => service.revoke_all(),
        _ => bail!("unknown MCP management command"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64};
    use ed25519_dalek::{Signer as _, SigningKey};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    struct PipeSink(mpsc::Sender<Value>);
    #[async_trait]
    impl Sink for PipeSink {
        async fn direct(&self, room: &str, _: &str, bytes: Vec<u8>) -> Result<()> {
            self.0
                .send(json!({"op":"message","room":room,"data":B64.encode(bytes)}))
                .await?;
            Ok(())
        }
    }

    fn fixture() -> (Arc<Service>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("mistl-mcp-test-{}", wire::id()));
        std::fs::create_dir(&dir).unwrap();
        let key = SigningKey::generate(&mut OsRng);
        let mut raw = vec![0xed, 1];
        raw.extend_from_slice(key.verifying_key().as_bytes());
        let did = format!("did:key:z{}", bs58::encode(raw).into_string());
        let service = Service::new(
            dir.join("state.json"),
            Signer {
                did,
                sign: Arc::new(move |b| key.sign(b).to_bytes().to_vec()),
            },
            "interop".into(),
            "gateway-test".into(),
            Arc::default(),
        )
        .unwrap();
        (service, dir)
    }

    #[test]
    fn pair_code_is_single_use_and_revoke_persists_only_gateway_state() {
        let (service, dir) = fixture();
        let first = service.new_pair().unwrap();
        assert!(service.new_pair().is_err());
        assert!(
            service
                .decide(
                    first["id"].as_str().unwrap(),
                    Some(Grant {
                        read: true,
                        ..Grant::default()
                    })
                )
                .is_err()
        );
        assert!(
            !service
                .statuses()
                .to_string()
                .contains(first["code"].as_str().unwrap())
        );
        assert_eq!(service.revoke_all().unwrap()["epoch"], 2);
        assert_eq!(service.statuses()[0]["state"], "revoked");
        let saved: Value =
            serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
        assert!(wire::exact_keys(&saved, &["seed", "epoch", "revoked"]));
        assert_eq!(saved["epoch"], 2);
        std::fs::remove_file(dir.join("state.json")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[tokio::test]
    async fn mcp_provider_status_tracks_live_and_disconnected_catalogs() {
        let (service, dir) = fixture();
        assert_eq!(service.provider_status(), json!([]));
        let now = credentials::now();
        let origin = "https://example.test";
        let grant = Grant {
            read: true,
            ..Grant::default()
        };
        let tools = vec![
            json!({"name":"project.create","inputSchema":{"type":"object"},"annotations":{"destructiveHint":false}}),
            json!({"name":"group.list","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}),
        ];
        let ticket = "private-ticket-id";
        let key = Key {
            room: "room".into(),
            peer: "peer".into(),
            sid: "sid".into(),
        };
        let (link, mut provider) = crate::mcp::test_provider_pair(ProviderIdentity {
            namespace: "world".into(),
            origin: origin.into(),
            leaf_did: "did:example:test".into(),
            granted: grant,
        });
        let closed = provider.closed.clone();
        {
            let mut s = service.state.lock().unwrap();
            for (id, expires) in [(ticket, now + 60), ("expired-ticket", now)] {
                s.pins.push(Pin {
                    did: "did:example:test".into(),
                    origin: origin.into(),
                    ticket_id: id.into(),
                    pair_id: "private-pair-id".into(),
                    expires,
                    last_seen: now,
                });
            }
        }
        let status = service.provider_status();
        assert_eq!(status.as_array().unwrap().len(), 1);
        assert!(status[0]["namespace"].is_null());
        assert_eq!(status[0]["connected"], false);
        {
            let mut s = service.state.lock().unwrap();
            s.sessions.insert(
                key,
                Inbox {
                    tx: mpsc::channel(1).0,
                    closed: closed.clone(),
                    provider: Some((ticket.into(), "world".into())),
                },
            );
            s.catalogs.insert(
                (ticket.into(), "world".into()),
                Link::catalog_summary(&tools, grant),
            );
        }
        let status = service.provider_status();
        assert_eq!(status[0]["connected"], true);
        assert_eq!(status[0]["catalog_ready"], false);
        assert_eq!(status[0]["tools"][0]["available"], false);
        let provider_task = tokio::spawn(async move {
            while let Some(request) = provider.rx.recv().await {
                let result = match request["method"].as_str().unwrap() {
                    "initialize" => {
                        json!({"protocolVersion":crate::mcp::rpc::VERSION,"capabilities":{"tools":{}},"serverInfo":{"name":"test","version":"1"}})
                    }
                    "tools/list" => json!({"tools":tools}),
                    "ping" => json!({}),
                    _ => continue,
                };
                if provider
                    .tx
                    .send(crate::mcp::rpc::ok(request["id"].clone(), result))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        service.gateway.register(link).await.unwrap();
        let status = service.provider_status();
        assert_eq!(status[0]["namespace"], "world");
        assert_eq!(status[0]["origin"], origin);
        assert_eq!(status[0]["catalog_ready"], true);
        assert_eq!(status[0]["last_seen"], now);
        assert_eq!(
            status[0]["tools"],
            json!([
                {"name":"group.list","risk":"read","allowed":true,"available":true},
                {"name":"project.create","risk":"write","allowed":false,"available":false}
            ])
        );
        assert!(!status.to_string().contains(ticket));
        assert!(!status.to_string().contains("private-pair-id"));
        closed.cancel();
        let status = service.provider_status();
        assert_eq!(status[0]["connected"], false);
        assert_eq!(status[0]["catalog_known"], true);
        assert_eq!(status[0]["catalog_ready"], false);
        assert_eq!(status[0]["tools"][0]["available"], false);
        service.revoke_all().unwrap();
        assert_eq!(service.provider_status(), json!([]));
        provider_task.abort();
        std::fs::remove_file(dir.join("state.json")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    /// Gateway to provider: decoded records land in the provider's inbox.
    struct InboxSink(mpsc::Sender<Value>);
    #[async_trait]
    impl Sink for InboxSink {
        async fn direct(&self, _: &str, _: &str, bytes: Vec<u8>) -> Result<()> {
            self.0.send(wire::parse(&bytes)?).await?;
            Ok(())
        }
    }

    /// Provider to gateway: records enter through the production router.
    struct RouteSink(Arc<Service>, Arc<dyn Sink>);
    #[async_trait]
    impl Sink for RouteSink {
        async fn direct(&self, room: &str, _: &str, bytes: Vec<u8>) -> Result<()> {
            let handle = tokio::runtime::Handle::current();
            self.0
                .route(&handle, room, "provider-test", &bytes, self.1.clone());
            Ok(())
        }
    }

    fn provider_exchange(service: &Arc<Service>, room: &str) -> Exchange {
        let (tx, rx) = mpsc::channel(64);
        Exchange {
            key: Key {
                room: room.into(),
                peer: "gateway-test".into(),
                sid: wire::id(),
            },
            rx,
            sink: Arc::new(RouteSink(service.clone(), Arc::new(InboxSink(tx)))),
            closed: CancellationToken::new(),
        }
    }

    async fn pending_review(service: &Service, phase: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let rows = service.statuses();
                if let Some(row) = rows
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|r| r["phase"] == phase && r["state"] == "pending")
                {
                    return row.clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("approval request did not appear")
    }

    /// `mistl mcp pair` only shows reviews whose `id` or `pair_id` is the
    /// pairing it started, so the id has to survive the reconnect that
    /// follows pairing.
    #[tokio::test]
    async fn namespace_review_keeps_the_pairing_id_after_reconnect() {
        let (service, dir) = fixture();
        let start = service.new_pair().unwrap();
        let pair_id = start["id"].as_str().unwrap();
        let code = start["code"].as_str().unwrap();
        let read = Some(Grant {
            read: true,
            ..Grant::default()
        });
        let key = SigningKey::generate(&mut OsRng);
        let mut raw = vec![0xed, 1];
        raw.extend_from_slice(key.verifying_key().as_bytes());
        let did = format!("did:key:z{}", bs58::encode(raw).into_string());
        let sign = |b: &[u8]| key.sign(b).to_bytes().to_vec();
        let private = [7u8; 32];

        // Pair: the provider learns the gateway key and receives a ticket.
        let mut io = provider_exchange(&service, &channel::pairing_room(code).unwrap());
        let prologue = channel::prologue(&io.key.room, "provider-test", "gateway-test").unwrap();
        let psk = channel::psk(code).unwrap();
        let mut hs = Handshake::pair(Role::Initiator, &prologue, &private, &psk).unwrap();
        io.send_data("mcp.pair.challenge", &hs.write().unwrap())
            .await
            .unwrap();
        hs.read(&io.receive("mcp.pair.proof").await.unwrap())
            .unwrap();
        io.send_data("mcp.pair.proof", &hs.write().unwrap())
            .await
            .unwrap();
        let mut binding = hs.finish().unwrap();
        io.send_data("mcp.pair.proof", &binding.local(&did, sign).unwrap())
            .await
            .unwrap();
        binding
            .accept(&io.receive("mcp.pair.proof").await.unwrap(), None)
            .unwrap();
        let (mut cipher, _, gateway_key) = binding.finish().unwrap();
        io.send_control(
            &mut cipher,
            "mcp.pair.grant",
            json!({"origin":"https://notes.example"}),
        )
        .await
        .unwrap();
        let row = pending_review(&service, "origin").await;
        assert_eq!(row["id"], pair_id);
        service.decide(pair_id, read).unwrap();
        let granted = io.open(&mut cipher, "mcp.pair.grant").await.unwrap();
        assert_ne!(granted["ticket"]["id"], pair_id);

        // Reconnect with the ticket and publish a catalog.
        let mut io = provider_exchange(&service, granted["room"].as_str().unwrap());
        let prologue = channel::prologue(&io.key.room, "provider-test", "gateway-test").unwrap();
        let mut hs =
            Handshake::reconnect(Role::Initiator, &prologue, &private, Some(&gateway_key)).unwrap();
        io.send_data("mcp.auth.challenge", &hs.write().unwrap())
            .await
            .unwrap();
        hs.read(&io.receive("mcp.auth.proof").await.unwrap())
            .unwrap();
        let mut binding = hs.finish().unwrap();
        io.send_data("mcp.auth.proof", &binding.local(&did, sign).unwrap())
            .await
            .unwrap();
        binding
            .accept(&io.receive("mcp.auth.proof").await.unwrap(), None)
            .unwrap();
        let (mut cipher, _, _) = binding.finish().unwrap();
        io.send_control(
            &mut cipher,
            "mcp.auth.grant",
            json!({"ticket":granted["ticket"],"namespace":"notes","title":"Notes","bootNonce":service.boot,"limits":wire::limits()}),
        )
        .await
        .unwrap();
        io.open(&mut cipher, "mcp.auth.accept").await.unwrap();
        let mut reassembly = wire::Reassembler::new(service.budget.clone());
        let provider = tokio::spawn(async move {
            while let Some(record) = io.rx.recv().await {
                let Ok(Some(request)) = reassembly.accept(&mut cipher, &io.key.sid, record) else {
                    continue;
                };
                let result = match request["method"].as_str() {
                    Some("initialize") => {
                        json!({"protocolVersion":crate::mcp::rpc::VERSION,"capabilities":{"tools":{}},"serverInfo":{"name":"test","version":"1"}})
                    }
                    Some("tools/list") => {
                        json!({"tools":[{"name":"list","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}]})
                    }
                    _ => continue,
                };
                let reply = crate::mcp::rpc::ok(request["id"].clone(), result);
                for frame in wire::split(&mut cipher, &io.key.sid, &reply).unwrap() {
                    io.send(frame).await.unwrap();
                }
            }
        });
        let row = pending_review(&service, "namespace").await;
        assert_eq!(row["namespace"], "notes");
        assert_eq!(row["pair_id"], pair_id);

        // Approving that request publishes the tool.
        service.decide(row["id"].as_str().unwrap(), read).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while service.gateway.list(None).unwrap()["tools"]
                .as_array()
                .unwrap()
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("approved tool was not published");
        provider.abort();
        service.gateway.close();
        std::fs::remove_file(dir.join("state.json")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    /// Set MISTLIB_MCP_DIST to the SDK's built index.js. The actual provider
    /// runtime talks to the production service through a directed pipe.
    #[tokio::test]
    #[ignore = "requires a built external mistlib-mcp SDK and Node.js"]
    async fn sdk_interop() {
        let (service, dir) = fixture();
        let start = service.new_pair().unwrap();
        let mut child = tokio::process::Command::new("node")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/scripts/test-mcp-interop.mjs"
            ))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut input = child.stdin.take().unwrap();
        let (send, mut receive) = mpsc::channel::<Value>(128);
        let sink = Arc::new(PipeSink(send.clone()));
        send.send(json!({"op":"code","code":start["code"]}))
            .await
            .unwrap();
        let writer = tokio::spawn(async move {
            while let Some(v) = receive.recv().await {
                if input.write_all(format!("{v}\n").as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let handle = tokio::runtime::Handle::current();
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        let mut called = false;
        let mut paired = false;
        let mut origin_approved = false;
        let mut namespace_approved = false;
        let mut call = None;
        tokio::time::timeout(Duration::from_secs(45),async {
            loop {
                tokio::select! {
                    line = output.next_line() => {
                        let line = line.unwrap().expect("SDK exited before interop completed");
                        let v: Value = serde_json::from_str(&line).unwrap();
                        let room = v["room"].as_str().unwrap_or("");
                        match v["op"].as_str().unwrap() {
                            "join" => { sink.direct(room,"provider-test",service.hello()).await.unwrap(); },
                            "leave" => service.disconnect(room,"provider-test"),
                            "send" => service.route(&handle,room,"provider-test",&B64.decode(v["data"].as_str().unwrap()).unwrap(),sink.clone()),
                            "paired" => { paired = true; },
                            "done" => { assert!(called); break; },
                            other => panic!("unknown test message {other}"),
                        }
                    }
                    _ = tick.tick() => {
                        for row in service.statuses().as_array().unwrap() {
                            if row["state"] == "pending" {
                                assert!(service.gateway.list(None).unwrap()["tools"].as_array().unwrap().is_empty());
                                if row["phase"] == "origin" { assert_eq!(row["origin"],"https://notes.example"); origin_approved = true; }
                                else { assert_eq!(row["namespace"],"interop"); assert_eq!(row["pair_id"],start["id"]); namespace_approved = true; }
                                service.decide(row["id"].as_str().unwrap(),Some(Grant {read:true,..Grant::default()})).unwrap();
                            }
                        }
                        let (tools, bound) = service.gateway.list_bound(None).unwrap();
                        if !called && call.is_none() && !tools["tools"].as_array().unwrap().is_empty() {
                            assert!(paired && origin_approved && namespace_approved);
                            assert_eq!(tools["tools"][0]["name"],"interop__echo");
                            let binding = bound[0].1;
                            let gateway = service.gateway.clone();
                            call = Some(tokio::spawn(async move {
                                let text = "あ💡x".repeat(4000);
                                // The SDK verifies the definition digest the gateway attaches.
                                let result = gateway.call("interop-test","interop__echo",binding,json!({"text":text}),&CancellationToken::new(),Duration::from_secs(10)).await.unwrap();
                                assert_eq!(result["structuredContent"]["text"],text);
                            }));
                        }
                        if call.as_ref().is_some_and(|c| c.is_finished()) {
                            call.take().unwrap().await.unwrap(); called = true;
                            service.revoke_all().unwrap();
                            assert!(service.gateway.list(None).unwrap()["tools"].as_array().unwrap().is_empty());
                            send.send(json!({"op":"done"})).await.unwrap();
                        }
                    }
                }
            }
        }).await.unwrap();
        writer.abort();
        assert!(
            tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        service.gateway.close();
        std::fs::remove_file(dir.join("state.json")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
