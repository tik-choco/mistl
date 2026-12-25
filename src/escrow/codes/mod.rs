//! The root's side of vault code distribution: every device of this identity
//! gets the same code, so its apps show the same data. The messages and rules
//! are in the protocol repository, `docs/plans/auth/vault.md`.
//!
//! One worker handles messages, removals and rooms in turn. A code only goes
//! to a device that may have it at the moment of sending ([`eligible`]).

mod core;
mod set;
#[cfg(test)]
mod tests;
mod wire;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};

pub(crate) use self::core::Standing;
use self::core::{Core, File, Todo};
use self::wire::{Body, HostState, Hosted};
use super::vault::Vault;
use super::{Service, local};
use crate::daemon::AppState;
use crate::identity::sidecar;
use crate::net::session::{self, AuthenticatedPeer, Purpose};

const FILE: &str = "vault.json";
const TICK: Duration = Duration::from_secs(5);
/// Before the codes are read again after an error, such as a locked key store.
const RETRY: Duration = Duration::from_secs(60);
const SESSION_WAIT: Duration = Duration::from_secs(15);
const MAX_PER_MINUTE: usize = 60;
/// Less free space than this counts as full.
const MIN_FREE: u64 = 1024 * 1024;

static QUEUE: OnceLock<mpsc::Sender<(AuthenticatedPeer, Body)>> = OnceLock::new();
static WAKE: LazyLock<Notify> = LazyLock::new(Notify::new);
static CORE: Mutex<Option<Core>> = Mutex::new(None);
/// Why there is no [`CORE`], and the state of the open rooms.
static REPORT: Mutex<Report> = Mutex::new(Report {
    error: None,
    open: BTreeMap::new(),
});

struct Report {
    error: Option<String>,
    open: BTreeMap<String, HostState>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Whether `device` may have the codes of `own` now.
fn eligible(own: &str, device: &str) -> bool {
    crate::identity::join::ensure_can_issue().is_ok()
        && crate::identity::grants::holds_vault_grant(own, device, now()).unwrap_or(false)
}

/// Messages of each device in the last minute.
#[derive(Default)]
struct Rate(HashMap<String, VecDeque<i64>>);

impl Rate {
    fn take(&mut self, did: &str, now: i64) -> bool {
        self.0.retain(|_, times| {
            times.retain(|at| (*at..*at + 60_000).contains(&now));
            !times.is_empty()
        });
        let times = self.0.entry(did.to_owned()).or_default();
        let allowed = times.len() < MAX_PER_MINUTE;
        if allowed {
            times.push_back(now);
        }
        allowed
    }
}

/// Takes a message of an authenticated capability session. `false` if it is
/// none of ours. Nobody is told why a message was dropped.
pub(crate) fn on_message(peer: &AuthenticatedPeer, own: &str, bytes: &[u8]) -> bool {
    static RATE: LazyLock<Mutex<Rate>> = LazyLock::new(Mutex::default);
    let Ok(body) = wire::parse(bytes) else {
        return false;
    };
    #[cfg(debug_assertions)]
    if matches!(
        body,
        Body::Codes { .. } | Body::Heads { .. } | Body::Hosted { .. }
    ) {
        lock(&DEBUG).push(String::from_utf8_lossy(bytes).into_owned());
    }
    if eligible(own, peer.did())
        && lock(&RATE).take(peer.did(), now())
        && let Some(queue) = QUEUE.get()
    {
        let _ = queue.try_send((peer.clone(), body));
    }
    true
}

/// A device was revoked: replace the code without waiting for the timer.
pub(crate) fn device_removed() {
    WAKE.notify_one();
}

/// The newest saved file. Another identity's is set aside, not overwritten.
fn load(own: &str) -> Result<File> {
    let mut newest: Option<File> = None;
    for bytes in sidecar::load(FILE)? {
        let file = File::parse(&bytes)?;
        if newest.as_ref().is_none_or(|known| known.rev < file.rev) {
            newest = Some(file);
        }
    }
    let Some(file) = newest else {
        return Ok(File::new(own));
    };
    if file.root != own {
        let tag = &super::protocol::digest(file.root.as_bytes())[..16];
        sidecar::save(&format!("vault.{tag}.json"), &to_bytes(&file)?)?;
        return Ok(File::new(own));
    }
    Ok(file)
}

fn to_bytes(file: &File) -> Result<zeroize::Zeroizing<Vec<u8>>> {
    Ok(serde_json::to_vec(file)?.into())
}

/// Runs `f` on the core off the async threads: it derives keys and writes.
async fn with_core<R: Send + 'static>(
    f: impl FnOnce(&mut Core) -> Result<R> + Send + 'static,
) -> Result<R> {
    tokio::task::spawn_blocking(move || f(lock(&CORE).as_mut().context("not ready")?)).await?
}

pub(crate) fn start(state: Arc<AppState>) {
    let (queue, messages) = mpsc::channel(256);
    if QUEUE.set(queue).is_ok() {
        tokio::spawn(run(state, messages));
    }
}

async fn run(state: Arc<AppState>, mut messages: mpsc::Receiver<(AuthenticatedPeer, Body)>) {
    let mut timer = tokio::time::interval(TICK);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut worker: Option<Worker> = None;
    let mut retry = tokio::time::Instant::now();
    loop {
        let message = tokio::select! {
            message = messages.recv() => message,
            _ = timer.tick() => None,
            () = WAKE.notified() => None,
        };
        if worker.is_none() {
            // Nothing to do, or to open, before the first device asks.
            let wanted = message.is_some() || sidecar::exists(FILE);
            if !wanted || tokio::time::Instant::now() < retry {
                continue;
            }
            match Worker::open(&state).await {
                Ok(opened) => {
                    lock(&REPORT).error = None;
                    worker = opened;
                }
                Err(error) => {
                    // Never start over with an empty set: devices would get a
                    // second vault.
                    let error = format!("{error:#}");
                    tracing::warn!(%error, "vault codes are not available");
                    lock(&REPORT).error = Some(error);
                    retry = tokio::time::Instant::now() + RETRY;
                }
            }
        }
        let Some(worker) = &mut worker else {
            continue;
        };
        let done = match message {
            Some((peer, body)) => worker.message(&peer, body).await,
            None => worker.tick().await,
        };
        if let Err(error) = done {
            tracing::warn!(error = %format!("{error:#}"), "vault codes");
        }
    }
}

struct Worker {
    state: Arc<AppState>,
    own: String,
    service: Arc<Service>,
    open: BTreeMap<String, Vault>,
    /// What each device was last told about each room it asked for.
    told: HashMap<(String, String), HostState>,
    /// Rooms that could not be opened, to report each only once.
    failed: BTreeSet<String>,
}

impl Worker {
    /// `None` while there is no identity or it is another root's device.
    async fn open(state: &Arc<AppState>) -> Result<Option<Self>> {
        if crate::identity::stored_did().is_none()
            || crate::identity::join::ensure_can_issue().is_err()
        {
            return Ok(None);
        }
        let identity = crate::identity::current(state).await?;
        let own = identity.did().to_owned();
        let root = own.clone();
        let file = tokio::task::spawn_blocking(move || load(&root)).await??;
        let service = local(state).await?;
        let save = Box::new(|file: &File| sidecar::save(FILE, &to_bytes(file)?));
        *lock(&CORE) = Some(Core::new(file, service.clone(), save));
        Ok(Some(Self {
            state: state.clone(),
            own,
            service,
            open: BTreeMap::new(),
            told: HashMap::new(),
            failed: BTreeSet::new(),
        }))
    }

    async fn message(&mut self, peer: &AuthenticatedPeer, body: Body) -> Result<()> {
        let (own, did) = (self.own.clone(), peer.did().to_owned());
        let Todo {
            mut replies,
            announce,
            host,
        } = with_core(move |core| {
            // Again: the message waited for its turn.
            if !eligible(&own, &did) {
                return Ok(Todo::default());
            }
            let standing = crate::auth_state::vault_standing(&own)?;
            core.receive(&did, body, &standing, now())
        })
        .await?;
        self.sync_rooms().await?;
        if !host.is_empty() {
            let states: Option<Vec<_>> = host
                .into_iter()
                .map(|(room, accepted)| {
                    let state = if accepted {
                        self.room_state(&room)?
                    } else {
                        HostState::RoomsFull
                    };
                    Some(Hosted { room, state })
                })
                .collect();
            // Without an answer the device asks again, and the timer tells it
            // about rooms that open later.
            if let Some(rooms) = states {
                for hosted in &rooms {
                    // A refused room is not kept: the device has to ask again.
                    if hosted.state != HostState::RoomsFull {
                        let key = (peer.did().to_owned(), hosted.room.clone());
                        self.told.insert(key, hosted.state);
                    }
                }
                replies.push(Body::Hosted { rooms });
            }
        }
        for reply in &replies {
            self.send(peer, reply)?;
        }
        if announce {
            self.announce(Some(peer.did())).await?;
        }
        Ok(())
    }

    async fn tick(&mut self) -> Result<()> {
        let own = self.own.clone();
        let mesh = self.service.mesh.lock().unwrap().clone();
        let changed = with_core(move |core| {
            let standing = crate::auth_state::vault_standing(&own)?;
            core.tick(&standing, now(), |room| {
                mesh.as_ref()
                    .is_some_and(|mesh| mesh.settled(room).is_some())
            })
        })
        .await?;
        self.sync_rooms().await?;
        if changed {
            self.announce(None).await?;
        }
        self.tell_room_changes().await
    }

    /// Opens and closes rooms to match the core.
    async fn sync_rooms(&mut self) -> Result<()> {
        if !self.state.network.permitted() {
            return Ok(());
        }
        let wanted = with_core(|core| Ok(core.rooms())).await?;
        let gone: Vec<_> = self
            .open
            .iter()
            .filter(|(room, vault)| !wanted.contains(*room) || !vault.is_open())
            .map(|(room, _)| room.clone())
            .collect();
        for room in gone {
            if let Some(vault) = self.open.remove(&room) {
                vault.close().await;
            }
        }
        for room in wanted {
            if self.open.contains_key(&room) {
                continue;
            }
            match Vault::open(&self.state, &room, None).await {
                Ok(vault) => {
                    self.failed.remove(&room);
                    self.open.insert(room.clone(), vault);
                    with_core(move |core| core.opened(&room)).await?;
                }
                Err(error) => {
                    if self.failed.insert(room.clone()) {
                        tracing::warn!(%error, room, "could not open a vault room; retrying");
                    }
                }
            }
        }
        let open = self.open.keys();
        lock(&REPORT).open = open
            .filter_map(|room| Some((room.clone(), self.room_state(room)?)))
            .collect();
        Ok(())
    }

    /// `None` while the room could not be opened.
    fn room_state(&self, room: &str) -> Option<HostState> {
        let open =
            self.open.contains_key(room) || self.service.joined.lock().unwrap().contains(room);
        open.then(|| {
            if self.service.repo.free_bytes() < MIN_FREE {
                HostState::StorageFull
            } else {
                HostState::Ready
            }
        })
    }

    fn send(&self, peer: &AuthenticatedPeer, body: &Body) -> Result<()> {
        if eligible(&self.own, peer.did()) {
            session::send_authenticated(peer, Purpose::Capability, &body.encode())?;
        }
        Ok(())
    }

    /// Sends `body` to `did` wherever it is connected.
    async fn send_to(&self, did: &str, body: &Body) {
        for (room, node) in crate::net::peer_auth::rooms_for_did(did) {
            let peer = crate::auth_state::capability_peer(&room, &node);
            let sent = match tokio::time::timeout(SESSION_WAIT, peer).await {
                Ok(Ok(peer)) if peer.did() == did => self.send(&peer, body),
                Ok(Err(error)) => Err(error),
                _ => continue,
            };
            // It says hello when it connects again.
            if let Err(error) = sent {
                tracing::debug!(%error, "could not send vault codes");
            }
        }
    }

    async fn announce(&self, except: Option<&str>) -> Result<()> {
        let Some(set) = with_core(|core| Ok(core.set().cloned())).await? else {
            return Ok(());
        };
        let body = Body::codes(&set);
        let devices = crate::auth_state::vault_standing(&self.own)?.devices;
        let sends = devices
            .iter()
            .filter(|did| Some(did.as_str()) != except && eligible(&self.own, did))
            .map(|did| self.send_to(did, &body));
        futures_util::future::join_all(sends).await;
        Ok(())
    }

    async fn tell_room_changes(&mut self) -> Result<()> {
        let hosted = with_core(|core| Ok(core.hosted().clone())).await?;
        self.told
            .retain(|(did, room), _| hosted.get(room).is_none_or(|by| by.contains(did)));
        for (room, devices) in hosted {
            let Some(state) = self.room_state(&room) else {
                continue;
            };
            for did in devices {
                let key = (did, room.clone());
                if self.told.get(&key) == Some(&state) {
                    continue;
                }
                let rooms = vec![Hosted {
                    room: room.clone(),
                    state,
                }];
                self.send_to(&key.0, &Body::Hosted { rooms }).await;
                self.told.insert(key, state);
            }
        }
        Ok(())
    }
}

pub(super) async fn handle(cmd: &str, args: Value) -> Result<Value> {
    if cmd == "escrow.vault.release" {
        let room = args["room"].as_str().context("missing room")?.to_owned();
        let released = room.clone();
        with_core(move |core| core.release(&released)).await?;
        WAKE.notify_one();
        return Ok(json!({ "released": room }));
    }
    if cmd != "escrow.vault.status" {
        bail!("unknown escrow command: {cmd}");
    }
    let (mut status, hosted) = tokio::task::spawn_blocking(|| {
        lock(&CORE)
            .as_ref()
            .map(|core| (core.status(), core.hosted().clone()))
            .unwrap_or_else(|| (json!({}), BTreeMap::new()))
    })
    .await?;
    let report = lock(&REPORT);
    let hosted: Vec<_> = hosted
        .into_iter()
        .map(|(room, devices)| {
            json!({"state": report.open.get(&room), "room": room, "devices": devices})
        })
        .collect();
    status["hosted"] = json!(hosted);
    status["error"] = json!(report.error);
    Ok(status)
}

/// Answers received while acting as a device, for the live test only.
#[cfg(debug_assertions)]
static DEBUG: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Debug builds only: lets the live test speak as a device, which mistl itself
/// never does. Sends `message` to the root `did`, or returns the answers.
#[cfg(debug_assertions)]
pub(super) async fn debug(args: Value) -> Result<Value> {
    let Some(message) = args["message"].as_str() else {
        return Ok(json!({ "received": std::mem::take(&mut *lock(&DEBUG)) }));
    };
    let did = args["did"].as_str().context("missing did")?;
    let (room, node) = crate::net::peer_auth::rooms_for_did(did)
        .into_iter()
        .next()
        .context("not connected")?;
    let peer = crate::auth_state::capability_peer(&room, &node).await?;
    session::send_authenticated(&peer, Purpose::Capability, message.as_bytes())?;
    Ok(json!({}))
}
