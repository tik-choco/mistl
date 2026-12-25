//! State exchange over a DID-authenticated capability session.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use mist_auth::canonical::{self, MAX_INTEGER};
use mist_auth::did;
use mist_auth::grant::Grant;
use mist_auth::state::{self, Outcome, RootState, State, StateStore};
use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::storage::{Store, lower_hex, remember_devices};
use crate::net::session::AuthenticatedPeer;

const MAX_WIRE_BYTES: usize = 512 * 1024;
const MAX_SUMMARIES: usize = 64;
pub(super) const MAX_RECORDS: usize = 8;
const MAX_PEERS: usize = 1024;
const MINUTE: i64 = 60_000;
const ROUTE_LIFETIME: i64 = 65 * MINUTE;
const ROOT_BURST: i64 = 5;
const PEER_PER_MINUTE: usize = 10;
const STALE: i64 = 24 * 60 * MINUTE;
const RETRY_RESPONSE: i64 = 5_000;
const MAX_DROPPED_PER_ROOT: usize = 2 * state::MAX_RECORDS;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(super) enum Tag {
    #[serde(rename = "mist-auth")]
    Auth,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub(super) enum Message {
    Have { t: Tag, v: u8, states: Vec<Summary> },
    Want { t: Tag, v: u8, roots: Vec<String> },
    State { t: Tag, v: u8, records: Vec<String> },
    Grant { t: Tag, v: u8, grants: Vec<String> },
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Summary {
    root: String,
    seq: i64,
    digest: String,
    conflict: Vec<String>,
}

impl Message {
    pub(super) fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() > MAX_WIRE_BYTES {
            return None;
        }
        let msg: Self = serde_json::from_slice(raw).ok()?;
        let valid_did = |root: &str| did::verifying_key(root).is_ok();
        let valid = match &msg {
            Self::Have { v, states, .. } => {
                *v == 1
                    && states.len() <= MAX_SUMMARIES
                    && states.iter().all(|entry| {
                        (1..=MAX_INTEGER).contains(&entry.seq)
                            && lower_hex(&entry.digest, 64)
                            && entry.conflict.len() <= 2
                            && entry.conflict.iter().all(|digest| lower_hex(digest, 64))
                            && valid_did(&entry.root)
                    })
            }
            Self::Want { v, roots, .. } => {
                *v == 1 && roots.len() <= MAX_SUMMARIES && roots.iter().all(|root| valid_did(root))
            }
            Self::State { v, records, .. } => *v == 1 && records.len() <= MAX_RECORDS,
            Self::Grant { v, grants, .. } => *v == 1 && grants.len() <= MAX_RECORDS,
        };
        valid.then_some(msg)
    }

    pub(super) fn encode(&self) -> anyhow::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut encoder = serde_json::Serializer::new(&mut bytes);
        let mut map = encoder.serialize_map(Some(4))?;
        let (t, v, kind) = match self {
            Self::Have { t, v, .. } => (t, v, "have"),
            Self::Want { t, v, .. } => (t, v, "want"),
            Self::State { t, v, .. } => (t, v, "state"),
            Self::Grant { t, v, .. } => (t, v, "grant"),
        };
        map.serialize_entry("t", t)?;
        map.serialize_entry("v", v)?;
        map.serialize_entry("type", kind)?;
        match self {
            Self::Have { states, .. } => map.serialize_entry("states", states)?,
            Self::Want { roots, .. } => map.serialize_entry("roots", roots)?,
            Self::State { records, .. } => map.serialize_entry("records", records)?,
            Self::Grant { grants, .. } => map.serialize_entry("grants", grants)?,
        }
        map.end()?;
        anyhow::ensure!(
            bytes.len() <= MAX_WIRE_BYTES,
            "capability message exceeds 512 KiB"
        );
        Ok(bytes)
    }

    fn have(states: Vec<Summary>) -> Self {
        Self::Have {
            t: Tag::Auth,
            v: 1,
            states,
        }
    }

    fn want(roots: Vec<String>) -> Self {
        Self::Want {
            t: Tag::Auth,
            v: 1,
            roots,
        }
    }

    fn state(records: Vec<String>) -> Self {
        Self::State {
            t: Tag::Auth,
            v: 1,
            records,
        }
    }

    pub(super) fn grant(grants: Vec<String>) -> Self {
        Self::Grant {
            t: Tag::Auth,
            v: 1,
            grants,
        }
    }
}

pub(super) type Outbound = (AuthenticatedPeer, Message);

#[derive(Default)]
struct Peer {
    seen: i64,
    dropped: BTreeMap<String, Dropped>,
}

#[derive(Default)]
struct Dropped {
    digests: BTreeMap<String, i64>,
    retry_after: i64,
}

struct Bucket {
    credits: i64,
    at: i64,
}

impl Bucket {
    fn available(&self, now: i64) -> i64 {
        (self.credits + now.saturating_sub(self.at).clamp(0, ROOT_BURST * MINUTE))
            .min(ROOT_BURST * MINUTE)
    }
}

#[derive(Default)]
pub(super) struct Gossip {
    peers: HashMap<AuthenticatedPeer, Peer>,
    shared: HashMap<String, BTreeMap<String, i64>>,
    roots: HashMap<String, Bucket>,
    peer_rates: HashMap<String, VecDeque<i64>>,
}

impl Gossip {
    fn note(&mut self, peer: &AuthenticatedPeer, now: i64) {
        if !self.peers.contains_key(peer)
            && self.peers.len() >= MAX_PEERS
            && let Some(oldest) = self
                .peers
                .iter()
                .min_by_key(|(_, info)| info.seen)
                .map(|(peer, _)| peer.clone())
        {
            self.peers.remove(&oldest);
        }
        self.peers.entry(peer.clone()).or_default().seen = now;
    }

    pub(super) fn share(&mut self, peer: &AuthenticatedPeer, grant: &Grant, now: i64) {
        self.note(peer, now);
        if self.shared.len() >= MAX_PEERS && !self.shared.contains_key(peer.did()) {
            return;
        }
        let roots = self.shared.entry(peer.did().to_owned()).or_default();
        for link in grant.links().iter().filter(|link| link.exp > now) {
            if roots.len() < state::MAX_ROOTS || roots.contains_key(&link.issuer) {
                roots
                    .entry(link.issuer.clone())
                    .and_modify(|exp| *exp = (*exp).max(link.exp))
                    .or_insert(link.exp);
            }
        }
    }

    fn related(
        &self,
        store: &StateStore,
        own: &str,
        peer: &AuthenticatedPeer,
        root: &str,
        now: i64,
    ) -> bool {
        root == own
            || root == peer.did()
            || predecessor(store, own) == Some(root)
            || succeeded_root(store, peer.did()) == Some(root)
            || self
                .shared
                .get(peer.did())
                .and_then(|roots| roots.get(root))
                .is_some_and(|exp| *exp > now)
    }

    fn shared_roots(
        &self,
        store: &StateStore,
        own: &str,
        peer: &AuthenticatedPeer,
        now: i64,
    ) -> BTreeSet<String> {
        let mut roots = BTreeSet::from([own.to_owned(), peer.did().to_owned()]);
        roots.extend(predecessor(store, own).map(str::to_owned));
        roots.extend(succeeded_root(store, peer.did()).map(str::to_owned));
        if let Some(shared) = self.shared.get(peer.did()) {
            roots.extend(
                shared
                    .iter()
                    .filter(|(_, exp)| **exp > now)
                    .map(|(did, _)| did.clone()),
            );
        }
        roots
    }

    pub(super) fn established(
        &mut self,
        store: &StateStore,
        own: &str,
        known: &[&str],
        peer: &AuthenticatedPeer,
        now: i64,
    ) -> Vec<Outbound> {
        self.note(peer, now);
        let mut summaries = Vec::new();
        let mut want = Vec::new();
        for did in self.shared_roots(store, own, peer, now) {
            if let Some(stored) = store.root(&did)
                && let Some(latest) = stored.latest()
            {
                summaries.push(Summary {
                    root: did,
                    seq: latest.sequence(),
                    digest: latest.digest().to_owned(),
                    conflict: stored
                        .conflict_evidence()
                        .into_iter()
                        .flatten()
                        .map(|record| record.digest().to_owned())
                        .collect(),
                });
            } else if known.contains(&did.as_str()) || store.root(&did).is_some() {
                want.push(did);
            }
        }
        let mut out: Vec<_> = summaries
            .chunks(MAX_SUMMARIES)
            .map(|states| (peer.clone(), Message::have(states.to_vec())))
            .collect();
        if out.is_empty() {
            out.push((peer.clone(), Message::have(Vec::new())));
        }
        out.extend(wants(peer, want));
        out.extend(predecessor_records(store, peer));
        out
    }

    pub(super) fn request_missing(
        &self,
        store: &StateStore,
        peer: &AuthenticatedPeer,
        grant: &Grant,
        now: i64,
    ) -> Vec<Outbound> {
        let roots: BTreeSet<_> = grant
            .links()
            .iter()
            .filter(|link| {
                store
                    .root(&link.issuer)
                    .and_then(|root| root.latest_usable(now))
                    .is_none_or(|latest| latest.timestamp() < now - STALE)
            })
            .map(|link| link.issuer.clone())
            .collect();
        wants(peer, roots.into_iter().collect())
    }

    pub(super) fn records_for_grant(
        &self,
        store: &StateStore,
        peer: &AuthenticatedPeer,
        grant: &Grant,
    ) -> Vec<Outbound> {
        let roots: BTreeSet<_> = grant
            .links()
            .iter()
            .map(|link| link.issuer.as_str())
            .collect();
        pack_states(
            peer,
            roots.into_iter().flat_map(|root| records_for(store, root)),
        )
    }

    pub(super) fn receive(
        &mut self,
        store: &mut Store,
        own: &str,
        known: &[&str],
        peer: &AuthenticatedPeer,
        message: Message,
        now: i64,
    ) -> Vec<Outbound> {
        self.note(peer, now);
        match message {
            Message::Have { states, .. } => {
                let roots: BTreeSet<_> = states
                    .into_iter()
                    .filter_map(|state| {
                        (self.related(&store.signed, own, peer, &state.root, now)
                            && (known.contains(&state.root.as_str())
                                || store.signed.root(&state.root).is_some()
                                || (state.root == peer.did()
                                    && store
                                        .signed
                                        .roots()
                                        .any(|(_, root)| root.commits_to(&state.root))))
                            && store.signed.root(&state.root).is_none_or(|stored| {
                                stored
                                    .latest()
                                    .is_none_or(|latest| latest.sequence() < state.seq)
                                    || !contains_digest(stored, &state.digest)
                                    || state
                                        .conflict
                                        .iter()
                                        .any(|digest| !contains_digest(stored, digest))
                            }))
                        .then_some(state.root)
                    })
                    .collect();
                wants(peer, roots.into_iter().collect())
            }
            Message::Want { roots, .. } => {
                let roots: BTreeSet<_> = roots.into_iter().collect();
                pack_states(
                    peer,
                    roots
                        .iter()
                        .filter(|root| self.related(&store.signed, own, peer, root, now))
                        .flat_map(|root| records_for(&store.signed, root)),
                )
            }
            Message::State { records, .. } => self.ingest(store, own, known, peer, records, now),
            Message::Grant { .. } => Vec::new(),
        }
    }

    fn ingest(
        &mut self,
        store: &mut Store,
        own: &str,
        known: &[&str],
        peer: &AuthenticatedPeer,
        records: Vec<String>,
        now: i64,
    ) -> Vec<Outbound> {
        let mut changed = false;
        let mut from_peer = false;
        let mut forward = BTreeMap::<String, Vec<String>>::new();
        for raw in records {
            // This is the received record string, before any JSON reserialization.
            if raw.len() > state::MAX_BYTES {
                continue;
            }
            let Ok(doc) = canonical::parse(raw.as_bytes()) else {
                continue;
            };
            let Some(root) = doc.get("root").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if root.len() != 56
                || (!known.contains(&root)
                    && store.signed.root(root).is_none()
                    && doc
                        .get("pred")
                        .and_then(|pred| pred.get("root"))
                        .and_then(serde_json::Value::as_str)
                        .is_none_or(|pred| {
                            store
                                .signed
                                .root(pred)
                                .is_none_or(|stored| !stored.commits_to(root))
                        }))
            {
                continue;
            }
            let Ok(encoded) = canonical::serialize(&doc) else {
                continue;
            };
            let digest = hex::encode(Sha256::digest(encoded.as_bytes()));
            if store
                .signed
                .root(root)
                .is_some_and(|stored| contains_digest(stored, &digest))
            {
                self.received(peer, root, &digest);
                continue;
            }
            if !self.admit(root, peer.did(), now) {
                if self.related(&store.signed, own, peer, root, now)
                    && let Some(info) = self.peers.get_mut(peer)
                    && (info.dropped.len() < state::MAX_ROOTS || info.dropped.contains_key(root))
                {
                    let dropped = info.dropped.entry(root.to_owned()).or_default();
                    if dropped.digests.len() < MAX_DROPPED_PER_ROOT {
                        dropped.digests.insert(digest, now);
                    }
                }
                continue;
            }
            self.received(peer, root, &digest);
            let Ok(result) = store.signed.ingest(raw.as_bytes(), known, now) else {
                continue;
            };
            changed |= result.outcome != Outcome::Duplicate;
            from_peer |= result.outcome != Outcome::Duplicate && root == peer.did();
            if result.outcome == Outcome::Updated
                && root == own
                && let Some(latest) = store.signed.root(root).and_then(RootState::latest)
            {
                remember_devices(
                    store.local.entry(root.to_owned()).or_default(),
                    latest.devices(),
                );
            }
            if result.new_conflict || result.new_revocation || result.outcome == Outcome::Updated {
                let extra = forward.entry(root.to_owned()).or_default();
                if result.new_revocation {
                    extra.push(encoded);
                }
            }
        }
        if changed && store.save().is_err() {
            return Vec::new();
        }
        let mut out = Vec::new();
        if from_peer {
            out.extend(predecessor_records(&store.signed, peer));
        }
        for (root, extra) in forward {
            out.extend(self.forward(&store.signed, own, &root, Some(peer.did()), now, &extra));
        }
        out
    }

    fn admit(&mut self, root: &str, peer: &str, now: i64) -> bool {
        if self.peer_rates.len() >= MAX_PEERS && !self.peer_rates.contains_key(peer) {
            return false;
        }
        let times = self.peer_rates.entry(peer.to_owned()).or_default();
        times.retain(|at| now.saturating_sub(*at) < MINUTE);
        if times.len() >= PEER_PER_MINUTE {
            return false;
        }
        // Bound the transient table even for invalid records with a predecessor.
        if self.roots.len() >= 2 * state::MAX_ROOTS && !self.roots.contains_key(root) {
            return false;
        }
        let bucket = self.roots.entry(root.to_owned()).or_insert(Bucket {
            credits: ROOT_BURST * MINUTE,
            at: now,
        });
        let credits = bucket.available(now);
        if credits < MINUTE {
            return false;
        }
        bucket.credits = credits - MINUTE;
        bucket.at = bucket.at.max(now);
        times.push_back(now);
        true
    }

    pub(super) fn forward(
        &self,
        store: &StateStore,
        own: &str,
        root: &str,
        except: Option<&str>,
        now: i64,
        extra: &[String],
    ) -> Vec<Outbound> {
        let mut records = records_for(store, root);
        for raw in extra {
            if !records.contains(raw) {
                records.push(raw.clone());
            }
        }
        self.peers
            .keys()
            .filter(|peer| Some(peer.did()) != except && self.related(store, own, peer, root, now))
            .flat_map(|peer| pack_states(peer, records.clone()))
            .collect()
    }

    pub(super) fn retry(&mut self, store: &StateStore, own: &str, now: i64) -> Vec<Outbound> {
        self.peers
            .retain(|_, info| now.saturating_sub(info.seen) < ROUTE_LIFETIME);
        for info in self.peers.values_mut() {
            info.dropped.retain(|_, dropped| {
                dropped
                    .digests
                    .retain(|_, at| now.saturating_sub(*at) < ROUTE_LIFETIME);
                !dropped.digests.is_empty()
            });
        }
        self.shared.retain(|_, roots| {
            roots.retain(|_, exp| *exp > now);
            !roots.is_empty()
        });
        self.roots
            .retain(|_, bucket| bucket.available(now) < ROOT_BURST * MINUTE);
        self.peer_rates.retain(|_, times| {
            times.retain(|at| now.saturating_sub(*at) < MINUTE);
            !times.is_empty()
        });
        let mut requests = Vec::new();
        for (peer, info) in &self.peers {
            if self
                .peer_rates
                .get(peer.did())
                .is_some_and(|times| times.len() >= PEER_PER_MINUTE)
            {
                continue;
            }
            let ready: Vec<_> = info
                .dropped
                .iter()
                .filter(|(root, dropped)| {
                    dropped.retry_after <= now
                        && self.related(store, own, peer, root, now)
                        && self
                            .roots
                            .get(*root)
                            .is_none_or(|bucket| bucket.available(now) >= MINUTE)
                })
                .map(|(root, _)| root.clone())
                .collect();
            requests.extend(wants(peer, ready));
        }
        requests
    }

    pub(super) fn sent(&mut self, peer: &AuthenticatedPeer, msg: &Message, now: i64) {
        if let Message::Want { roots, .. } = msg
            && let Some(info) = self.peers.get_mut(peer)
        {
            for root in roots {
                if let Some(dropped) = info.dropped.get_mut(root) {
                    dropped.retry_after = now + RETRY_RESPONSE;
                }
            }
        }
    }

    fn received(&mut self, peer: &AuthenticatedPeer, root: &str, digest: &str) {
        if let Some(info) = self.peers.get_mut(peer)
            && let Some(dropped) = info.dropped.get_mut(root)
        {
            dropped.digests.remove(digest);
            if dropped.digests.is_empty() {
                info.dropped.remove(root);
            }
        }
    }
}

fn contains_digest(root: &RootState, digest: &str) -> bool {
    root.records()
        .chain(root.conflict_evidence().into_iter().flatten())
        .any(|state| state.digest() == digest)
}

fn records_for(store: &StateStore, did: &str) -> Vec<String> {
    let Some(root) = store.root(did) else {
        return Vec::new();
    };
    let Some(latest) = root.latest() else {
        return Vec::new();
    };
    let mut cover_devices: BTreeMap<_, _> = latest
        .revocations()
        .devices
        .iter()
        .map(|entry| (entry.did.as_str(), entry.at))
        .collect();
    let mut cover_grants: BTreeMap<_, _> = latest
        .revocations()
        .grants
        .iter()
        .map(|entry| (entry.id.as_str(), entry.at))
        .collect();
    let mut records = vec![latest];
    for record in root.conflict_evidence().into_iter().flatten() {
        if !records.iter().any(|old| old.digest() == record.digest()) {
            records.push(record);
        }
        covers(record, &mut cover_devices, &mut cover_grants);
    }
    for record in root.records().skip(1) {
        if covers(record, &mut cover_devices, &mut cover_grants)
            && !records.iter().any(|old| old.digest() == record.digest())
        {
            records.push(record);
        }
    }
    records
        .into_iter()
        .filter_map(|record| record.to_json().ok())
        .collect()
}

fn covers<'a>(
    record: &'a State,
    devices: &mut BTreeMap<&'a str, i64>,
    grants: &mut BTreeMap<&'a str, i64>,
) -> bool {
    fn advance<'a>(map: &mut BTreeMap<&'a str, i64>, id: &'a str, at: i64) -> bool {
        if map.get(id).is_some_and(|old| *old <= at) {
            return false;
        }
        map.insert(id, at);
        true
    }

    let mut changed = false;
    for entry in &record.revocations().devices {
        changed |= advance(devices, &entry.did, entry.at);
    }
    for entry in &record.revocations().grants {
        changed |= advance(grants, &entry.id, entry.at);
    }
    changed
}

/// The root that `did` says it took over from.
fn predecessor<'a>(store: &'a StateStore, did: &str) -> Option<&'a str> {
    let pred = store.root(did)?.latest()?.predecessor()?;
    Some(pred.root.as_str())
}

/// The root that `did` took over from, if that root committed to it.
fn succeeded_root<'a>(store: &'a StateStore, did: &str) -> Option<&'a str> {
    predecessor(store, did).filter(|root| store.successors(root).any(|(new, _)| new == did))
}

/// A successor gets the records of the root it took over from: they list the
/// devices it may bring back.
fn predecessor_records(store: &StateStore, peer: &AuthenticatedPeer) -> Vec<Outbound> {
    succeeded_root(store, peer.did())
        .map(|root| pack_states(peer, records_for(store, root)))
        .unwrap_or_default()
}

fn pack_states(
    peer: &AuthenticatedPeer,
    records: impl IntoIterator<Item = String>,
) -> Vec<Outbound> {
    let records: Vec<_> = records.into_iter().collect();
    records
        .chunks(MAX_RECORDS)
        .map(|chunk| (peer.clone(), Message::state(chunk.to_vec())))
        .collect()
}

fn wants(peer: &AuthenticatedPeer, roots: Vec<String>) -> Vec<Outbound> {
    roots
        .chunks(MAX_SUMMARIES)
        .map(|chunk| (peer.clone(), Message::want(chunk.to_vec())))
        .collect()
}
