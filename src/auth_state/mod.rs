//! Signed state records and capability-session exchange.
//!
//! Get authorization roots before acquiring the state lock.

mod gossip;
mod storage;
mod succession;
#[cfg(test)]
mod tests;

use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use mist_auth::Reject;
use mist_auth::grant::{self, Grant};
use mist_auth::state::{DeviceKind, RootState, State, StateStore};
use serde_json::{Value, json};

use self::gossip::{Gossip, Message, Outbound};
use self::storage::{Pending, Store, effective_devices, effective_revocations};
use crate::daemon::AppState;
use crate::identity::{self, Identity};
use crate::net::session::{self, AuthenticatedPeer, Purpose};

pub(crate) use succession::{
    check_can_commit, commit_next, issue_succession, predecessor_of, restorable, takeover,
};

const CAPABILITY: Purpose = Purpose::Capability;
const RETRY_DISTRIBUTION: i64 = 15 * 60_000;
const NOTICE: &str = "State records list device DIDs, kinds, and count. Everyone who receives a record can see this list, and published lists cannot be withdrawn.";

#[derive(Default)]
struct Service {
    store: Store,
    gossip: Gossip,
    own: Option<String>,
    initialized: bool,
    distribute_at: Option<i64>,
}

static SERVICE: LazyLock<Mutex<Service>> = LazyLock::new(Default::default);

fn service() -> MutexGuard<'static, Service> {
    SERVICE.lock().expect("state records lock")
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn known_roots(own: &str) -> Vec<String> {
    let mut roots = crate::authz::known_roots();
    roots.push(own.to_owned());
    roots.extend(predecessor_of(own));
    roots.sort_unstable();
    roots.dedup();
    roots
}

fn own_root() -> Option<String> {
    let own = service().own.clone();
    own.or_else(identity::stored_did)
}

pub(crate) fn init(data_dir: Result<std::path::PathBuf>) {
    let mut svc = service();
    if svc.initialized {
        return;
    }
    match data_dir {
        Ok(dir) => svc.store = Store::open(&dir),
        Err(error) => svc.store.fail(&error),
    }
    svc.initialized = true;
}

/// An empty store in memory, as after a first start.
#[cfg(test)]
pub(crate) fn init_for_test() {
    service().initialized = true;
}

impl Service {
    fn available(&self) -> Result<()> {
        ensure!(self.initialized, "Authentication state is still starting");
        self.store.available()
    }
}

/// Reads signed records and local revocations, including revocations awaiting a signature.
pub fn with<R>(f: impl FnOnce(&StateStore) -> R) -> R {
    f(&service().store.signed)
}

/// True while saved records are unavailable: no Grant may be accepted then.
pub fn blocked() -> bool {
    service().available().is_err()
}

/// Keeps the issuers of a grant that the authenticated holder presented, so
/// that their records are accepted, and asks that peer for missing ones.
pub fn track_presented(grant: &Grant, holder: &str, room: &str, node: &str) -> Result<(), Reject> {
    let peer = session::authenticated_peer(room, node, CAPABILITY).ok_or("no-session")?;
    if peer.did() != holder {
        return Err("audience");
    }
    let own = own_root().ok_or("state-unavailable")?;
    let known = known_roots(&own);
    let known: Vec<_> = known.iter().map(String::as_str).collect();
    let now = now();
    let outbound = {
        let mut svc = service();
        svc.available().map_err(|_| "state-unavailable")?;
        svc.store
            .signed
            .track_presented_grant(grant, holder, &known, now)?;
        svc.store.save().map_err(|_| "state-unavailable")?;
        svc.gossip.share(&peer, grant, now);
        svc.gossip
            .request_missing(&svc.store.signed, &peer, grant, now)
    };
    dispatch(outbound);
    Ok(())
}

/// Lists the holder of a new `device` grant in this identity's own record.
pub fn device_added(identity: &Identity, did: &str, kind: DeviceKind) -> Result<()> {
    let mut svc = service();
    svc.available()?;
    let now = now();
    let first = svc
        .store
        .signed
        .root(identity.did())
        .and_then(RootState::latest)
        .is_none_or(|latest| latest.devices().is_empty());
    if first && let Some(notice) = notice() {
        tracing::info!("{notice}");
    }
    if svc.store.device_added(identity, did, kind, now)? {
        svc.distribute_at = Some(now);
    }
    Ok(())
}

/// Whether the grant `id` that `root` (this identity) gave to `device` may be
/// replaced: both are in good standing in its readable, undisputed record.
pub fn may_reissue(root: &str, device: &str, id: &str) -> bool {
    let svc = service();
    if svc.available().is_err() {
        return false;
    }
    let states = &svc.store.signed;
    let stored = states.root(root);
    let empty = Pending::default();
    let queued = svc.store.local.get(root).map_or(&empty, |l| &l.queued);
    states.retired_at(root).is_none()
        && states.retired_at(device).is_none()
        && stored.is_none_or(|stored| {
            stored.conflict_evidence().is_none()
                && !stored.revocation_overflow()
                && stored.revoked_grant_at(id).is_none()
        })
        && !queued.revoked_grants.contains_key(id)
        // Leaves out revoked devices.
        && effective_devices(stored.and_then(RootState::latest), queued, stored)
            .iter()
            .any(|listed| listed.did == device)
}

/// The kind of `device` if `root`'s record lists it and it is not revoked.
fn listed_kind(root: &str, device: &str) -> Option<DeviceKind> {
    let svc = service();
    svc.available().ok()?;
    let stored = svc.store.signed.root(root);
    let empty = Pending::default();
    let queued = svc.store.local.get(root).map_or(&empty, |l| &l.queued);
    effective_devices(stored.and_then(RootState::latest), queued, stored)
        .into_iter()
        .find(|listed| listed.did == device)
        .map(|listed| listed.kind)
}

/// Listed, unrevoked devices of this identity's own record.
pub(crate) fn live_devices(own: &str) -> Result<Vec<String>> {
    let svc = service();
    svc.available()?;
    let stored = svc.store.signed.root(own);
    let empty = Pending::default();
    let queued = svc.store.local.get(own).map_or(&empty, |l| &l.queued);
    Ok(
        effective_devices(stored.and_then(RootState::latest), queued, stored)
            .into_iter()
            .map(|device| device.did)
            .collect(),
    )
}

/// What this identity's own record says to the vault codes it hands out.
pub(crate) fn vault_standing(own: &str) -> Result<crate::escrow::codes::Standing> {
    use sha2::{Digest, Sha256};
    let devices = live_devices(own)?;
    let svc = service();
    svc.available()?;
    let stored = svc.store.signed.root(own);
    let empty = Pending::default();
    let queued = svc.store.local.get(own).map_or(&empty, |l| &l.queued);
    let revoked = effective_revocations(stored, queued).devices;
    let mut digest = Sha256::new();
    for device in &revoked {
        digest.update(device.did.as_bytes());
        digest.update(b"\n");
    }
    let follows = stored
        .and_then(RootState::latest)
        .and_then(State::predecessor)
        .is_some();
    Ok(crate::escrow::codes::Standing {
        devices,
        clean: revoked.is_empty() && !follows,
        revoked: hex::encode(digest.finalize()),
    })
}

/// The peer on an authenticated capability session, setting one up if needed.
pub async fn capability_peer(room: &str, node: &str) -> Result<AuthenticatedPeer> {
    session::authenticate(room, node, CAPABILITY).await
}

/// Sends grants that this identity issued to `peer`, without waiting.
pub fn send_issued(peer: &AuthenticatedPeer, grants: &[String]) -> Result<()> {
    let own = own_root().context("identity unavailable")?;
    for raw in grants {
        let grant = grant::check_shape(raw.as_bytes()).map_err(anyhow::Error::msg)?;
        let link = &grant.links()[0];
        ensure!(
            link.issuer == own && link.audience == peer.did(),
            "grant does not belong to this sender and recipient"
        );
    }
    for batch in grants.chunks(gossip::MAX_RECORDS) {
        send(peer, &Message::grant(batch.to_vec()))?;
    }
    Ok(())
}

/// Revokes grants that this identity issued.
pub fn revoke_grants(identity: &Identity, ids: &[String]) -> Result<()> {
    let mut svc = service();
    svc.available()?;
    let now = now();
    if svc.store.revoke_grants(identity, ids, now)? {
        svc.distribute_at = Some(now);
    }
    Ok(())
}

/// Revokes a device of this identity from a Unix millisecond timestamp.
pub fn revoke_device(identity: &Identity, did: &str, at: i64) -> Result<()> {
    let mut svc = service();
    svc.available()?;
    let now = now();
    if svc
        .store
        .revoke_devices(identity, [(did.to_owned(), at)], false, now)?
    {
        svc.distribute_at = Some(now);
        crate::escrow::codes::device_removed();
    }
    Ok(())
}

/// Visible to the user when a command adds a device.
pub fn notice() -> Option<&'static str> {
    Some(NOTICE)
}

/// Sends grants over a capability session, bound to the authenticated audience.
pub async fn send_grants(room: &str, node: &str, grants: &[String]) -> Result<()> {
    if grants.is_empty() {
        return Ok(());
    }
    let own = own_root().context("identity unavailable")?;
    ensure!(!blocked(), "authentication state is blocked");
    let peer = session::authenticate(room, node, CAPABILITY).await?;
    let mut presentations = Vec::new();
    for raw in grants {
        let grant = grant::check_shape(raw.as_bytes()).map_err(anyhow::Error::msg)?;
        let link = &grant.links()[0];
        if link.audience == own {
            presentations.push(grant);
        } else {
            ensure!(
                link.issuer == own && link.audience == peer.did(),
                "grant does not belong to this sender and recipient"
            );
        }
    }
    for batch in grants.chunks(gossip::MAX_RECORDS) {
        send(&peer, &Message::grant(batch.to_vec()))?;
    }
    for grant in presentations {
        push_to(&grant, &own, &peer)?;
    }
    Ok(())
}

/// Sends signed records for the issuers of a grant we present.
pub async fn push_for(grant: &Grant, room: &str, node: &str) -> Result<()> {
    let own = own_root().context("identity unavailable")?;
    let peer = session::authenticate(room, node, CAPABILITY).await?;
    push_to(grant, &own, &peer)
}

fn push_to(grant: &Grant, own: &str, peer: &AuthenticatedPeer) -> Result<()> {
    ensure!(
        grant.links()[0].audience == own,
        "grant is not held by this identity"
    );
    let known = known_roots(own);
    let known: Vec<_> = known.iter().map(String::as_str).collect();
    let now = now();
    let outbound = {
        let mut svc = service();
        svc.available()?;
        svc.store
            .signed
            .track_presented_grant(grant, own, &known, now)
            .map_err(anyhow::Error::msg)?;
        svc.store.save()?;
        svc.gossip.share(peer, grant, now);
        svc.gossip.records_for_grant(&svc.store.signed, peer, grant)
    };
    for (peer, msg) in outbound {
        send(&peer, &msg)?;
    }
    Ok(())
}

fn send(peer: &AuthenticatedPeer, msg: &Message) -> Result<()> {
    session::send_authenticated(peer, CAPABILITY, &msg.encode()?)
}

fn dispatch(outbound: Vec<Outbound>) -> bool {
    let mut sent = false;
    for (peer, msg) in outbound {
        match send(&peer, &msg) {
            Ok(()) => {
                service().gossip.sent(&peer, &msg, now());
                sent = true;
            }
            Err(error) => tracing::debug!(%error, "Could not send authentication state"),
        }
    }
    sent
}

fn on_established(peer: &AuthenticatedPeer) {
    let Some(own) = own_root() else { return };
    let known = known_roots(&own);
    let known: Vec<_> = known.iter().map(String::as_str).collect();
    let outbound = {
        let mut svc = service();
        if svc.available().is_err() {
            return;
        }
        let Service { store, gossip, .. } = &mut *svc;
        gossip.established(&store.signed, &own, &known, peer, now())
    };
    dispatch(outbound);
    // After our record, which the device needs to use some grants.
    identity::grants::device_connected(peer);
}

fn on_message(peer: &AuthenticatedPeer, bytes: &[u8]) {
    let Some(own) = own_root() else { return };
    let Some(message) = Message::decode(bytes) else {
        if crate::escrow::codes::on_message(peer, &own, bytes) {
            return;
        }
        let listed = listed_kind(&own, peer.did());
        identity::reopen::on_message(peer, &own, listed, bytes);
        return;
    };
    if let Message::Grant { grants, .. } = message {
        if blocked() {
            return;
        }
        let grants = routed_grants(grants, &own, peer.did());
        if !grants.is_empty() {
            crate::authz::receive_grants(peer, &grants);
        }
        return;
    }
    let known = known_roots(&own);
    let known: Vec<_> = known.iter().map(String::as_str).collect();
    let outbound = {
        let mut svc = service();
        if svc.available().is_err() {
            return;
        }
        let Service { store, gossip, .. } = &mut *svc;
        gossip.receive(store, &own, &known, peer, message, now())
    };
    dispatch(outbound);
}

fn routed_grants(grants: Vec<String>, own: &str, holder: &str) -> Vec<String> {
    grants
        .into_iter()
        .filter(|raw| {
            grant::check_shape(raw.as_bytes()).is_ok_and(|grant| {
                let link = &grant.links()[0];
                link.audience == holder || (link.audience == own && link.issuer == holder)
            })
        })
        .collect()
}

pub(crate) async fn start(app: Arc<AppState>) {
    let mut identity = None;
    if identity::stored_did().is_some()
        && let Ok(key) = identity::current(&app).await
    {
        initialize_own(&key);
        identity = Some(key);
    }
    if app.network.permitted() {
        session::register_established_handler(CAPABILITY, on_established);
        session::register_handler(CAPABILITY, on_message);
        let runtime = tokio::runtime::Handle::current();
        let known_runtime = runtime.clone();
        session::register_known_handler(CAPABILITY, move |room, node| {
            connect(&known_runtime, room, node);
        });
        crate::net::register_room_handler(move |event, room, node, _| {
            if event == crate::net::EVENT_PEER_CONNECTED
                && session::plaintext_sender(node, CAPABILITY).is_none()
            {
                connect(&runtime, room, node);
            }
        });
    }
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if identity.is_none() && (app.network.permitted() || identity::stored_did().is_some()) {
                match identity::current(&app).await {
                    Ok(key) => {
                        initialize_own(&key);
                        identity = Some(key);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Authentication state could not load the identity");
                        tokio::time::sleep(Duration::from_secs(15)).await;
                        continue;
                    }
                }
            }
            if let Some(identity) = &identity {
                run_tick(identity, app.network.permitted());
            }
        }
    });
}

fn connect(runtime: &tokio::runtime::Handle, room: &str, node: &str) {
    let (room, node) = (room.to_owned(), node.to_owned());
    runtime.spawn(async move {
        let _ = session::authenticate(&room, &node, CAPABILITY).await;
    });
}

fn initialize_own(identity: &Identity) {
    let mut svc = service();
    svc.own = Some(identity.did().to_owned());
    if svc.available().is_err() {
        return;
    }
    let now = now();
    let root = identity.did();
    let already_imported = svc
        .store
        .local
        .get(root)
        .is_some_and(|local| local.imported_revocations);
    if !already_imported && let Err(error) = import_revocations(&mut svc.store, identity, now) {
        svc.store.fail(&error);
        return;
    }
    if svc
        .store
        .signed
        .root(root)
        .and_then(RootState::latest)
        .is_some()
    {
        svc.distribute_at = Some(now);
    }
}

fn import_revocations(store: &mut Store, identity: &Identity, now: i64) -> Result<()> {
    // load_latest ignores damaged documents. Check for that case before treating
    // a missing document as the expected first-run state.
    let path = crate::config::data_dir()?.join("identity/revocations.json");
    let Some(wire) = crate::statefile::read_optional_json(&path)
        .context("read identity/revocations.json for mistsign import")?
    else {
        return Ok(());
    };
    let document = identity::revocation::parse(&wire).context(
        "checking mistsign revocations; restore identity/revocations.json from a known-good backup",
    )?;
    if document.issuer != identity.did() {
        return Ok(());
    }
    store.revoke_devices(
        identity,
        document
            .entries
            .into_iter()
            .map(|entry| (entry.leaf, entry.revoked_at.timestamp_millis())),
        true,
        now,
    )?;
    Ok(())
}

fn run_tick(identity: &Identity, online: bool) {
    let now = now();
    let own = identity.did();
    let (retry, distribution, due) = {
        let mut svc = service();
        if svc.available().is_err() {
            return;
        }
        match svc.store.issue_due(identity, now) {
            Ok(true) => svc.distribute_at = Some(now),
            Ok(false) => {}
            Err(error) => {
                if svc.store.fault().is_none() {
                    svc.store.fail(&error);
                }
                return;
            }
        }
        if !online {
            return;
        }
        let Service { store, gossip, .. } = &mut *svc;
        let retry = gossip.retry(&store.signed, own, now);
        let due = svc.distribute_at.is_some_and(|at| at <= now);
        let distribution = if due {
            svc.distribute_at = Some(now + RETRY_DISTRIBUTION);
            svc.gossip
                .forward(&svc.store.signed, own, own, None, now, &[])
        } else {
            Vec::new()
        };
        (retry, distribution, due)
    };
    dispatch(retry);
    if !due {
        return;
    }
    if dispatch(distribution) {
        let mut svc = service();
        if svc.distribute_at == Some(now + RETRY_DISTRIBUTION) {
            svc.distribute_at = None;
        }
        return;
    }
    tokio::spawn(async {
        let runtime = tokio::runtime::Handle::current();
        for (room, peers) in crate::net::room_connections().await {
            for (node, state) in peers {
                if state.eq_ignore_ascii_case("connected")
                    && session::plaintext_sender(&node, CAPABILITY).is_none()
                {
                    connect(&runtime, &room, &node);
                }
            }
        }
    });
}

pub(crate) async fn handle(cmd: &str, args: Value, app: &AppState) -> Result<Value> {
    match cmd {
        "key.state" => {
            ensure!(
                args.get("resolve").is_none(),
                "State conflict resolution is not supported by this command"
            );
            let mut response = status(own_root().as_deref(), false);
            identity::join::describe(&mut response);
            Ok(response)
        }
        "key.devices" => Ok(status(own_root().as_deref(), true)),
        "key.revoke-device" => {
            let did = args
                .get("did")
                .and_then(Value::as_str)
                .context("missing device DID")?;
            let identity = identity::current(app).await?;
            let at = now();
            revoke_device(&identity, did, at)?;
            // The state record above is what counts; this only updates the list.
            if let Err(error) = identity::grants::mark_revoked(did, at) {
                tracing::warn!(%error, "could not mark the device's grants as revoked");
            }
            Ok(status(Some(identity.did()), false))
        }
        "key.next.set" => {
            identity::join::ensure_can_issue()?;
            let did = args
                .get("did")
                .and_then(Value::as_str)
                .context("missing successor DID")?;
            let identity = identity::current(app).await?;
            commit_next(&identity, did)?;
            Ok(status(Some(identity.did()), false))
        }
        _ => anyhow::bail!("unknown authentication state command {cmd}"),
    }
}

fn conflicts(root: &RootState) -> Vec<&str> {
    root.conflict_evidence()
        .into_iter()
        .flatten()
        .map(State::digest)
        .collect()
}

fn successors(states: &StateStore, root: &str) -> Vec<Value> {
    states
        .successors(root)
        .map(|(did, at)| json!({"did": did, "at": at}))
        .collect()
}

fn status(own: Option<&str>, devices_only: bool) -> Value {
    let svc = service();
    let states = &svc.store.signed;
    let root = own.and_then(|did| states.root(did));
    let latest = root.and_then(RootState::latest);
    let local = own.and_then(|did| svc.store.local.get(did));
    let empty = Pending::default();
    let queued = local.map_or(&empty, |local| &local.queued);
    let devices = effective_devices(latest, queued, root);
    let revoked = effective_revocations(root, queued);
    let conflict = root.map_or_else(Vec::new, conflicts);
    let next = queued
        .next
        .as_deref()
        .or_else(|| latest.and_then(State::next));
    let mut warnings = Vec::new();
    let blocked = svc.available().err().is_some_and(|error| {
        warnings.push(error.to_string());
        true
    });
    if !blocked && next.is_none() {
        warnings.push("No next root commitment is set.".into());
    }
    if !conflict.is_empty() {
        warnings.push("Own state records conflict. Issuance is stopped. Check both records through another channel.".into());
    }
    for (did, known) in states.roots() {
        if known.revocation_overflow() {
            warnings.push(format!(
                "Revocation limit exceeded for {did}. Grants from this root are refused."
            ));
        }
        if Some(did) == own {
            for (successor, _) in states.successors(did) {
                warnings.push(format!(
                    "Successor seen {successor}, check by another channel."
                ));
            }
        }
    }
    if devices_only {
        let mut history = local.map_or_else(Default::default, |local| local.devices.clone());
        for device in &devices {
            history
                .entry(device.did.clone())
                .or_insert_with(|| device.clone());
        }
        let rows: Vec<_> = history.values().map(|device| {
            let at = revoked.devices.iter().find(|entry| entry.did == device.did).map(|entry| entry.at);
            json!({"did": device.did, "kind": device.kind, "added": device.added, "revoked": at})
        }).collect();
        return json!({"devices": rows, "blocked": blocked, "warnings": warnings});
    }
    let others: Vec<_> = states
        .roots()
        .filter(|(did, _)| Some(*did) != own)
        .filter_map(|(did, root)| {
            let latest = root.latest()?;
            Some(json!({
                "root": did, "seq": latest.sequence(), "ts": latest.timestamp(),
                "conflict": conflicts(root), "successors": successors(states, did),
            }))
        })
        .collect();
    json!({
        "own": {
            "seq": latest.map(State::sequence), "ts": latest.map(State::timestamp),
            "digest": latest.map(State::digest), "devices": devices, "revoked": revoked,
            "next": next, "conflict": conflict, "queued": !queued.is_empty(),
            "spare": if next.is_some() { "set" } else { "missing" },
            "predecessor": latest.and_then(State::predecessor),
        },
        "others": others, "blocked": blocked, "warnings": warnings,
    })
}
