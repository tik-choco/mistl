use std::collections::{BTreeMap, BTreeSet};

use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    DAY, FIVE_MINUTES, Result, canonical, did, fields, grant::Grant, lower_hex, valid_time,
};

pub const DOMAIN: &str = "mist-state/v1\n";
pub const MAX_BYTES: usize = 49_152;
pub const MAX_DEVICES: usize = 64;
pub const MAX_DEVICE_REVOCATIONS: usize = 256;
pub const MAX_GRANT_REVOCATIONS: usize = 128;
pub const MAX_ROOTS: usize = 1024;
pub const MAX_PROVISIONAL_ROOTS: usize = 256;
pub const MAX_STORED_REVOCATIONS: usize = 1024;
pub const MAX_RECORDS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    Browser,
    Native,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    pub did: String,
    pub kind: DeviceKind,
    pub added: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Predecessor {
    pub root: String,
    pub at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceRevocation {
    pub did: String,
    pub at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GrantRevocation {
    pub id: String,
    pub at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Revocations {
    pub devices: Vec<DeviceRevocation>,
    pub grants: Vec<GrantRevocation>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    t: String,
    v: u8,
    root: String,
    seq: i64,
    ts: i64,
    prev: Option<String>,
    next: Option<String>,
    pred: Option<Predecessor>,
    devices: Vec<Device>,
    revoked: Revocations,
    sig: String,
}

impl Record {
    fn validate(&self) -> Result<(VerifyingKey, Signature)> {
        if self.t != "mist-state"
            || self.v != 1
            || !valid_time(self.seq)
            || self.seq == 0
            || !valid_time(self.ts)
            || (self.seq == 1) != self.prev.is_none()
            || [&self.prev, &self.next]
                .into_iter()
                .flatten()
                .any(|hex| !lower_hex(hex, 64))
        {
            return Err("schema");
        }
        let key = did::verifying_key(&self.root)?;
        if let Some(pred) = &self.pred {
            if pred.root == self.root || !valid_time(pred.at) {
                return Err("schema");
            }
            did::verifying_key(&pred.root)?;
        }
        if self.devices.len() > MAX_DEVICES
            || self.revoked.devices.len() > MAX_DEVICE_REVOCATIONS
            || self.revoked.grants.len() > MAX_GRANT_REVOCATIONS
            || !sorted(self.devices.iter().map(|device| device.did.as_str()))
            || !sorted(
                self.revoked
                    .devices
                    .iter()
                    .map(|device| device.did.as_str()),
            )
            || !sorted(self.revoked.grants.iter().map(|grant| grant.id.as_str()))
        {
            return Err("schema");
        }
        let valid_entry_time = |at| valid_time(at) && at <= self.ts + FIVE_MINUTES;
        for device in &self.devices {
            if device.did == self.root
                || !valid_entry_time(device.added)
                || self
                    .revoked
                    .devices
                    .binary_search_by(|entry| entry.did.cmp(&device.did))
                    .is_ok()
            {
                return Err("schema");
            }
            did::verifying_key(&device.did)?;
        }
        for device in &self.revoked.devices {
            if device.did == self.root || !valid_entry_time(device.at) {
                return Err("schema");
            }
            did::verifying_key(&device.did)?;
        }
        for grant in &self.revoked.grants {
            if !lower_hex(&grant.id, 32) || !valid_entry_time(grant.at) {
                return Err("schema");
            }
        }
        Ok((key, did::signature(&self.sig)?))
    }

    fn as_value(&self) -> Result<Value> {
        serde_json::to_value(self).map_err(|_| "schema")
    }
}

fn sorted<'a>(items: impl Iterator<Item = &'a str>) -> bool {
    let mut previous = None;
    for item in items {
        if previous.is_some_and(|previous| previous >= item) {
            return false;
        }
        previous = Some(item);
    }
    true
}

fn parse(raw: &[u8]) -> Result<(Record, VerifyingKey, Signature)> {
    if raw.len() > MAX_BYTES {
        return Err("size");
    }
    let document = canonical::parse(raw)?;
    if !fields(
        &document,
        &[
            "t", "v", "root", "seq", "ts", "prev", "next", "pred", "devices", "revoked", "sig",
        ],
        &[],
    ) {
        return Err("schema");
    }
    let record: Record = serde_json::from_value(document).map_err(|_| "schema")?;
    let (key, signature) = record.validate()?;
    Ok((record, key, signature))
}

/// A shape-checked State v1 record with a verified root signature.
#[derive(Clone, Debug)]
pub struct State {
    record: Record,
    digest: String,
}

impl State {
    pub fn parse(raw: &[u8]) -> Result<Self> {
        let (record, key, signature) = parse(raw)?;
        Self::verify_record(record, &key, &signature)
    }

    fn verify_record(record: Record, key: &VerifyingKey, signature: &Signature) -> Result<Self> {
        let value = record.as_value()?;
        let message = canonical::signing_string(DOMAIN, &value, "sig")?;
        did::verify_signature(key, message.as_bytes(), signature)?;
        let digest = did::sha256(canonical::serialize(&value)?.as_bytes());
        Ok(Self { record, digest })
    }

    pub fn to_json(&self) -> Result<String> {
        canonical::serialize(&self.record.as_value()?)
    }

    pub fn signing_string(&self) -> Result<String> {
        canonical::signing_string(DOMAIN, &self.record.as_value()?, "sig")
    }

    pub fn root(&self) -> &str {
        &self.record.root
    }

    pub fn sequence(&self) -> i64 {
        self.record.seq
    }

    pub fn timestamp(&self) -> i64 {
        self.record.ts
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn previous_digest(&self) -> Option<&str> {
        self.record.prev.as_deref()
    }

    pub fn next(&self) -> Option<&str> {
        self.record.next.as_deref()
    }

    pub fn predecessor(&self) -> Option<&Predecessor> {
        self.record.pred.as_ref()
    }

    pub fn devices(&self) -> &[Device] {
        &self.record.devices
    }

    pub fn revocations(&self) -> &Revocations {
        &self.record.revoked
    }

    fn conflicts_with(&self, other: &Self) -> bool {
        let (older, newer) = if self.sequence() < other.sequence() {
            (self, other)
        } else {
            (other, self)
        };
        older.sequence() == newer.sequence()
            || (older.sequence() + 1 == newer.sequence()
                && newer.previous_digest() != Some(older.digest()))
            || (older.next().is_some() && older.next() != newer.next())
            || older.predecessor() != newer.predecessor()
    }
}

pub fn successor_commitment(root: &str) -> Result<String> {
    did::verifying_key(root)?;
    Ok(did::sha256(root.as_bytes()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Duplicate,
    Conflict,
    Updated,
    Stale,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Ingested {
    pub outcome: Outcome,
    pub digest: String,
    pub new_conflict: bool,
    pub new_revocation: bool,
}

#[derive(Debug)]
pub struct RootState {
    hash: String,
    records: BTreeMap<i64, State>,
    evidence: Option<[State; 2]>,
    seen_next: BTreeSet<String>,
    seen_pred: BTreeMap<String, i64>,
    overflow: bool,
    revoked_devices: BTreeMap<String, i64>,
    revoked_grants: BTreeMap<String, i64>,
    pending_revocations: Revocations,
    persistent: bool,
    provisional_until: Option<i64>,
}

impl RootState {
    fn new(root: &str, provisional_until: Option<i64>) -> Self {
        Self {
            hash: did::sha256(root.as_bytes()),
            records: BTreeMap::new(),
            evidence: None,
            seen_next: BTreeSet::new(),
            seen_pred: BTreeMap::new(),
            overflow: false,
            revoked_devices: BTreeMap::new(),
            revoked_grants: BTreeMap::new(),
            pending_revocations: Revocations::default(),
            persistent: false,
            provisional_until,
        }
    }

    pub fn latest(&self) -> Option<&State> {
        self.records.values().next_back()
    }

    pub fn records(&self) -> impl Iterator<Item = &State> {
        self.records.values().rev()
    }

    pub fn latest_usable(&self, at: i64) -> Option<&State> {
        if !valid_time(at) {
            return None;
        }
        self.records
            .values()
            .rev()
            .find(|state| state.timestamp() <= at + FIVE_MINUTES)
    }

    pub fn conflict_evidence(&self) -> Option<&[State; 2]> {
        self.evidence.as_ref()
    }

    /// Whether a verified record committed to this possible successor DID.
    pub fn commits_to(&self, did: &str) -> bool {
        self.seen_next.contains(&did::sha256(did.as_bytes()))
    }

    pub fn revocation_overflow(&self) -> bool {
        self.overflow
    }

    pub fn revoked_devices(&self) -> &BTreeMap<String, i64> {
        &self.revoked_devices
    }

    pub fn revoked_grants(&self) -> &BTreeMap<String, i64> {
        &self.revoked_grants
    }

    pub fn revoked_device_at(&self, did: &str) -> Option<i64> {
        self.revoked_devices
            .get(did)
            .copied()
            .into_iter()
            .chain(
                self.pending_revocations
                    .devices
                    .iter()
                    .filter(|entry| entry.did == did)
                    .map(|entry| entry.at),
            )
            .min()
    }

    pub fn revoked_grant_at(&self, id: &str) -> Option<i64> {
        self.revoked_grants
            .get(id)
            .copied()
            .into_iter()
            .chain(
                self.pending_revocations
                    .grants
                    .iter()
                    .filter(|entry| entry.id == id)
                    .map(|entry| entry.at),
            )
            .min()
    }

    fn retained(&self, now: i64, known: bool) -> bool {
        self.persistent
            || if known {
                self.latest().is_some()
            } else {
                self.provisional_at(now)
            }
    }

    fn provisional_at(&self, now: i64) -> bool {
        self.provisional_until.is_some_and(|until| until > now)
    }

    fn merge(&mut self, state: State) -> Ingested {
        let seq = state.sequence();
        let mut result = Ingested {
            outcome: Outcome::Duplicate,
            digest: state.digest().to_owned(),
            new_conflict: false,
            new_revocation: false,
        };
        if self
            .records
            .get(&seq)
            .is_some_and(|other| other.digest() == state.digest())
            || self
                .evidence
                .iter()
                .flatten()
                .any(|other| other.digest() == state.digest())
        {
            return result;
        }

        let revoked = state.revocations();
        let (device_overflow, new_device) = union(
            &mut self.revoked_devices,
            revoked
                .devices
                .iter()
                .map(|entry| (entry.did.as_str(), entry.at)),
        );
        let (grant_overflow, new_grant) = union(
            &mut self.revoked_grants,
            revoked
                .grants
                .iter()
                .map(|entry| (entry.id.as_str(), entry.at)),
        );
        result.new_revocation =
            new_device || new_grant || (!self.overflow && (device_overflow || grant_overflow));
        self.overflow |= device_overflow || grant_overflow;
        if let Some(next) = state.next() {
            self.seen_next.insert(next.to_owned());
        }
        if let Some(pred) = state.predecessor() {
            insert_earliest(&mut self.seen_pred, &pred.root, pred.at);
        }

        if let Some(other) = self
            .records
            .values()
            .find(|other| state.conflicts_with(other))
        {
            result.new_conflict = self.evidence.is_none();
            if result.new_conflict {
                self.evidence = Some([other.clone(), state]);
            }
            result.outcome = Outcome::Conflict;
        } else {
            result.outcome = if self.latest().is_none_or(|latest| seq > latest.sequence()) {
                Outcome::Updated
            } else {
                Outcome::Stale
            };
            self.records.insert(seq, state);
            if self.records.len() > MAX_RECORDS {
                self.records.pop_first();
            }
        }
        result
    }
}

fn insert_earliest(map: &mut BTreeMap<String, i64>, id: &str, at: i64) -> bool {
    if let Some(old) = map.get_mut(id) {
        if at < *old {
            *old = at;
            return true;
        }
        false
    } else {
        map.insert(id.to_owned(), at);
        true
    }
}

fn union<'a>(
    map: &mut BTreeMap<String, i64>,
    entries: impl Iterator<Item = (&'a str, i64)>,
) -> (bool, bool) {
    let mut overflow = false;
    let mut changed = false;
    for (id, at) in entries {
        // Keep the lexicographically first entries regardless of arrival order.
        if map.len() == MAX_STORED_REVOCATIONS
            && map
                .last_key_value()
                .is_some_and(|(last, _)| id > last.as_str())
        {
            overflow = true;
            continue;
        }
        changed |= insert_earliest(map, id, at);
        if map.len() > MAX_STORED_REVOCATIONS {
            map.pop_last();
            overflow = true;
        }
    }
    (overflow, changed)
}

#[derive(Debug, Default)]
pub struct StateStore {
    roots: BTreeMap<String, RootState>,
    roots_by_hash: BTreeSet<(String, String)>,
}

impl StateStore {
    /// Apply trusted, local revocations while their signed record is queued.
    /// The queue is persisted separately and never advertised as signed state.
    pub fn set_pending_revocations(&mut self, did: &str, revoked: Revocations) {
        if let Some(root) = self.roots.get_mut(did) {
            root.pending_revocations = revoked;
        }
    }

    pub fn roots(&self) -> impl Iterator<Item = (&str, &RootState)> {
        self.roots.iter().map(|(did, root)| (did.as_str(), root))
    }

    pub fn root(&self, did: &str) -> Option<&RootState> {
        self.roots.get(did)
    }

    pub fn successors<'a>(&'a self, root: &'a str) -> impl Iterator<Item = (&'a str, i64)> {
        let mut successors = Vec::new();
        if let Some(predecessor) = self.root(root) {
            if predecessor.seen_next.len() < self.roots.len() {
                for hash in &predecessor.seen_next {
                    for (_, did) in self
                        .roots_by_hash
                        .range((hash.clone(), String::new())..)
                        .take_while(|(candidate, _)| candidate == hash)
                    {
                        if let Some(at) = self
                            .root(did)
                            .and_then(|candidate| candidate.seen_pred.get(root))
                        {
                            successors.push((did.as_str(), *at));
                        }
                    }
                }
                successors.sort_unstable_by_key(|&(did, _)| did);
            } else {
                successors.extend(self.roots().filter_map(|(did, candidate)| {
                    let at = *candidate.seen_pred.get(root)?;
                    predecessor
                        .seen_next
                        .contains(&candidate.hash)
                        .then_some((did, at))
                }));
            }
        }
        successors.into_iter()
    }

    pub fn retired_at(&self, root: &str) -> Option<i64> {
        self.successors(root).map(|(_, at)| at).min()
    }

    /// Admit a signed chain presented by its authenticated holder before requesting State.
    /// The caller must still verify the grant for each authorization decision.
    pub fn track_presented_grant(
        &mut self,
        grant: &Grant,
        holder: &str,
        known_roots: &[&str],
        now: i64,
    ) -> Result<()> {
        grant.check_presentation(holder, now)?;

        let known: BTreeSet<_> = known_roots.iter().copied().collect();
        self.prune(now, &known);
        let mut needed = BTreeMap::new();
        for link in grant.links() {
            let issuer = link.issuer.as_str();
            if !known.contains(issuer) {
                needed
                    .entry(issuer)
                    .and_modify(|exp: &mut i64| *exp = (*exp).max(link.exp))
                    .or_insert(link.exp);
            }
        }

        let provisional = self
            .roots
            .values()
            .filter(|root| root.provisional_until.is_some())
            .count();
        let new_roots = needed
            .keys()
            .filter(|&&did| self.root(did).is_none())
            .count();
        let new_provisional = needed
            .keys()
            .filter(|&&did| self.root(did).is_none_or(|root| !root.provisional_at(now)))
            .count();
        if provisional + new_provisional > MAX_PROVISIONAL_ROOTS {
            return Err("provisional-limit");
        }
        if self.roots.len() + new_roots > MAX_ROOTS {
            return Err("root-limit");
        }

        for (did, exp) in needed {
            let entry = self
                .roots
                .entry(did.to_owned())
                .or_insert_with(|| RootState::new(did, Some(exp)));
            entry.provisional_until =
                Some(entry.provisional_until.map_or(exp, |until| until.max(exp)));
        }
        Ok(())
    }

    pub fn prune_expired(&mut self, now: i64, known_roots: &[&str]) {
        if valid_time(now) {
            self.prune(now, &known_roots.iter().copied().collect());
        }
    }

    fn prune(&mut self, now: i64, known_roots: &BTreeSet<&str>) {
        let mut promoted = Vec::new();
        for &did in known_roots {
            if let Some(root) = self
                .roots
                .get_mut(did)
                .filter(|root| root.latest().is_some())
            {
                if !root.persistent {
                    root.persistent = true;
                    promoted.push(did.to_owned());
                }
                root.provisional_until = None;
            }
        }
        self.retain_successors(promoted);
        self.roots.retain(|did, root| {
            let known = known_roots.contains(did.as_str());
            if !root.retained(now, known) {
                if root.latest().is_some() {
                    self.roots_by_hash.remove(&(root.hash.clone(), did.clone()));
                }
                return false;
            }
            if known || !root.provisional_at(now) {
                root.provisional_until = None;
            }
            true
        });
    }

    fn retain_successors(&mut self, mut queue: Vec<String>) {
        // A verified succession must survive the expiration of a temporary grant.
        while let Some(did) = queue.pop() {
            let promoted: Vec<_> = self
                .successors(&did)
                .filter_map(|(did, _)| {
                    self.root(did)
                        .filter(|root| !root.persistent)
                        .map(|_| did.to_owned())
                })
                .collect();
            for did in &promoted {
                if let Some(root) = self.roots.get_mut(did) {
                    root.persistent = true;
                    root.provisional_until = None;
                }
            }
            queue.extend(promoted);
        }
    }

    pub fn ingest(&mut self, raw: &[u8], known_roots: &[&str], now: i64) -> Result<Ingested> {
        let (record, key, signature) = parse(raw)?;
        let root = record.root.as_str();
        let known = known_roots.contains(&root);
        let provisional = self
            .root(root)
            .is_some_and(|stored| stored.provisional_at(now));
        let predecessor = record.pred.as_ref().and_then(|pred| {
            self.root(&pred.root).filter(|stored| {
                stored.latest().is_some()
                    && stored.retained(now, known_roots.contains(&pred.root.as_str()))
            })
        });
        let linked = predecessor.is_some_and(|stored| stored.commits_to(root));
        if !known && !provisional && !linked {
            return Err(if predecessor.is_some() {
                "succession"
            } else {
                "unknown-root"
            });
        }

        let state = State::verify_record(record, &key, &signature)?;
        if !valid_time(now) || state.timestamp() > now + FIVE_MINUTES {
            return Err("future-ts");
        }
        if self.roots.len() >= MAX_ROOTS && !self.roots.contains_key(state.root()) {
            let known: BTreeSet<_> = known_roots.iter().copied().collect();
            if self
                .roots()
                .all(|(did, root)| root.retained(now, known.contains(did)))
            {
                return Err("root-limit");
            }
            self.prune(now, &known);
        }
        let did = state.root().to_owned();
        let store = self
            .roots
            .entry(did.clone())
            .or_insert_with(|| RootState::new(state.root(), None));
        if store.latest().is_none() {
            self.roots_by_hash
                .insert((store.hash.clone(), state.root().to_owned()));
        }
        let new_next = state
            .next()
            .is_some_and(|next| !store.seen_next.contains(next));
        let outcome = store.merge(state);
        if outcome.outcome != Outcome::Duplicate {
            let promoted = !store.persistent && (known || linked);
            store.persistent |= promoted;
            if known || promoted {
                store.provisional_until = None;
            }
            if store.persistent && (promoted || new_next) {
                self.retain_successors(vec![did]);
            }
        }
        Ok(outcome)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StateSnapshot {
    version: u8,
    roots: Vec<SavedRoot>,
    checksum: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SavedRoot {
    did: String,
    records: Vec<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    evidence: Option<[String; 2]>,
    seen_next: Vec<String>,
    seen_pred: Vec<(String, i64)>,
    overflow: bool,
    revoked_devices: Vec<(String, i64)>,
    revoked_grants: Vec<(String, i64)>,
    persistent: bool,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    provisional_until: Option<i64>,
}

impl StateStore {
    /// Capture the merge state, including facts learned from records already evicted.
    pub fn snapshot(&self) -> Result<StateSnapshot> {
        let roots = self
            .roots()
            .map(|(did, root)| SavedRoot::capture(did, root))
            .collect::<Result<Vec<_>>>()?;
        let version = 1;
        let checksum = snapshot_checksum(version, &roots)?;
        Ok(StateSnapshot {
            version,
            roots,
            checksum,
        })
    }

    /// Check the snapshot checksum, signed records, bounds and merge invariants.
    pub fn restore(snapshot: StateSnapshot) -> Result<Self> {
        let StateSnapshot {
            version,
            roots,
            checksum,
        } = snapshot;
        if version != 1
            || roots.len() > MAX_ROOTS
            || !sorted(roots.iter().map(|root| root.did.as_str()))
            || roots
                .iter()
                .filter(|root| root.provisional_until.is_some())
                .count()
                > MAX_PROVISIONAL_ROOTS
            || snapshot_checksum(version, &roots)? != checksum
        {
            return Err("snapshot");
        }

        let roots: BTreeMap<_, _> = roots
            .into_iter()
            .map(SavedRoot::restore)
            .collect::<Result<_>>()?;
        let roots_by_hash = roots
            .iter()
            .filter(|(_, root)| root.latest().is_some())
            .map(|(did, root)| (root.hash.clone(), did.clone()))
            .collect();
        Ok(Self {
            roots,
            roots_by_hash,
        })
    }
}

fn snapshot_checksum(version: u8, roots: &[SavedRoot]) -> Result<String> {
    let bytes = serde_json::to_vec(&(version, roots)).map_err(|_| "snapshot")?;
    Ok(did::sha256(&bytes))
}

impl SavedRoot {
    fn capture(did: &str, root: &RootState) -> Result<Self> {
        Ok(Self {
            did: did.to_owned(),
            records: root
                .records
                .values()
                .map(State::to_json)
                .collect::<Result<_>>()?,
            evidence: root
                .evidence
                .as_ref()
                .map(|[a, b]| Ok([a.to_json()?, b.to_json()?]))
                .transpose()?,
            seen_next: root.seen_next.iter().cloned().collect(),
            seen_pred: map_entries(&root.seen_pred),
            overflow: root.overflow,
            revoked_devices: map_entries(&root.revoked_devices),
            revoked_grants: map_entries(&root.revoked_grants),
            persistent: root.persistent,
            provisional_until: root.provisional_until,
        })
    }

    fn restore(self) -> Result<(String, RootState)> {
        let root_did = &self.did;
        let valid_did = |did: &str| did != root_did && did::verifying_key(did).is_ok();
        if did::verifying_key(root_did).is_err()
            || !self.persistent && self.provisional_until.is_none()
            || self
                .provisional_until
                .is_some_and(|until| until == 0 || !valid_time(until))
            || self.records.len() > MAX_RECORDS
            || !sorted(self.seen_next.iter().map(String::as_str))
            || self.seen_next.iter().any(|hash| !lower_hex(hash, 64))
            || !valid_entries(&self.seen_pred, valid_did)
            || self.revoked_devices.len() > MAX_STORED_REVOCATIONS
            || self.revoked_grants.len() > MAX_STORED_REVOCATIONS
            || !valid_entries(&self.revoked_devices, valid_did)
            || !valid_entries(&self.revoked_grants, |id| lower_hex(id, 32))
            || (self.overflow
                && self.revoked_devices.len().max(self.revoked_grants.len())
                    != MAX_STORED_REVOCATIONS)
        {
            return Err("snapshot");
        }
        if self.records.is_empty()
            && (self.persistent
                || self.evidence.is_some()
                || self.overflow
                || !self.seen_next.is_empty()
                || !self.seen_pred.is_empty()
                || !self.revoked_devices.is_empty()
                || !self.revoked_grants.is_empty())
        {
            return Err("snapshot");
        }
        let mut root = RootState::new(root_did, self.provisional_until);
        root.persistent = self.persistent;
        root.seen_next = self.seen_next.into_iter().collect();
        root.seen_pred = self.seen_pred.into_iter().collect();
        root.overflow = self.overflow;
        root.revoked_devices = self.revoked_devices.into_iter().collect();
        root.revoked_grants = self.revoked_grants.into_iter().collect();

        for raw in self.records {
            let record = restore_record(root_did, &root, &raw)?;
            if root
                .latest()
                .is_some_and(|latest| latest.sequence() >= record.sequence())
                || root
                    .records
                    .values()
                    .any(|other| record.conflicts_with(other))
            {
                return Err("snapshot");
            }
            root.records.insert(record.sequence(), record);
        }
        if let Some([a, b]) = self.evidence {
            let a = restore_record(root_did, &root, &a)?;
            let b = restore_record(root_did, &root, &b)?;
            if a.digest() == b.digest()
                || !a.conflicts_with(&b)
                || root
                    .records
                    .values()
                    .any(|record| record.digest() == b.digest())
            {
                return Err("snapshot");
            }
            root.evidence = Some([a, b]);
        }
        Ok((self.did, root))
    }
}

fn map_entries(map: &BTreeMap<String, i64>) -> Vec<(String, i64)> {
    map.iter()
        .map(|(key, &value)| (key.clone(), value))
        .collect()
}

fn valid_entries(entries: &[(String, i64)], valid_id: impl Fn(&str) -> bool) -> bool {
    sorted(entries.iter().map(|(key, _)| key.as_str()))
        && entries
            .iter()
            .all(|(key, at)| valid_time(*at) && valid_id(key))
}

fn restore_record(did: &str, root: &RootState, raw: &str) -> Result<State> {
    let record = State::parse(raw.as_bytes()).map_err(|_| "snapshot")?;
    if record.root() != did
        || record
            .next()
            .is_some_and(|next| !root.seen_next.contains(next))
        || record.predecessor().is_some_and(|pred| {
            root.seen_pred
                .get(&pred.root)
                .is_none_or(|at| *at > pred.at)
        })
        || record
            .revocations()
            .devices
            .iter()
            .any(|entry| !covered(root.overflow, &root.revoked_devices, &entry.did, entry.at))
        || record
            .revocations()
            .grants
            .iter()
            .any(|entry| !covered(root.overflow, &root.revoked_grants, &entry.id, entry.at))
    {
        return Err("snapshot");
    }
    Ok(record)
}

fn covered(overflow: bool, map: &BTreeMap<String, i64>, id: &str, at: i64) -> bool {
    match map.get(id) {
        Some(&saved) => saved <= at,
        None => {
            overflow
                && map.len() == MAX_STORED_REVOCATIONS
                && map
                    .last_key_value()
                    .is_some_and(|(last, _)| id > last.as_str())
        }
    }
}

#[derive(Debug)]
pub struct StateChanges<'a> {
    pub root: &'a str,
    /// A new commitment, or None to carry over the previous one.
    pub next: Option<&'a str>,
    /// The predecessor of an initial record, or None to carry it over.
    pub predecessor: Option<&'a Predecessor>,
    /// The complete active device list.
    pub devices: &'a [Device],
    /// New revocations to merge with all revocations in the previous record.
    pub revocations: &'a Revocations,
}

pub fn issue(
    previous: Option<&State>,
    changes: StateChanges<'_>,
    now: i64,
    sign: impl FnOnce(&[u8]) -> Vec<u8>,
) -> Result<State> {
    if !valid_time(now)
        || changes.root.len() != 56
        || changes.next.is_some_and(|hex| !lower_hex(hex, 64))
        || changes
            .predecessor
            .is_some_and(|pred| pred.root.len() != 56)
        || changes.devices.len() > MAX_DEVICES
        || changes.revocations.devices.len() > MAX_DEVICE_REVOCATIONS
        || changes.revocations.grants.len() > MAX_GRANT_REVOCATIONS
        || changes.devices.iter().any(|entry| entry.did.len() != 56)
        || changes
            .revocations
            .devices
            .iter()
            .any(|entry| entry.did.len() != 56)
        || changes
            .revocations
            .grants
            .iter()
            .any(|entry| !lower_hex(&entry.id, 32))
        || previous.is_some_and(|state| state.root() != changes.root)
    {
        return Err("schema");
    }
    let mut devices = changes.devices.to_vec();
    devices.sort_unstable_by(|a, b| a.did.cmp(&b.did));
    let next = changes
        .next
        .or_else(|| previous.and_then(State::next))
        .map(str::to_owned);
    let pred = changes
        .predecessor
        .or_else(|| previous.and_then(State::predecessor))
        .cloned();
    if previous.is_some_and(|previous| {
        previous.next().is_some() && previous.next() != next.as_deref()
            || previous.predecessor() != pred.as_ref()
    }) {
        return Err("conflict");
    }

    let mut revoked_devices = BTreeMap::new();
    let mut revoked_grants = BTreeMap::new();
    for revoked in previous
        .map(State::revocations)
        .into_iter()
        .chain([changes.revocations])
    {
        for entry in &revoked.devices {
            if !valid_time(entry.at) || entry.at > now + FIVE_MINUTES {
                return Err("schema");
            }
            insert_earliest(&mut revoked_devices, &entry.did, entry.at);
        }
        for entry in &revoked.grants {
            if !valid_time(entry.at) || entry.at > now + FIVE_MINUTES {
                return Err("schema");
            }
            insert_earliest(&mut revoked_grants, &entry.id, entry.at);
        }
    }
    let mut record = Record {
        t: "mist-state".to_owned(),
        v: 1,
        root: changes.root.to_owned(),
        seq: previous.map_or(1, |state| state.sequence() + 1),
        ts: now,
        prev: previous.map(|state| state.digest().to_owned()),
        next,
        pred,
        devices,
        revoked: Revocations {
            devices: revoked_devices
                .into_iter()
                .map(|(did, at)| DeviceRevocation { did, at })
                .collect(),
            grants: revoked_grants
                .into_iter()
                .map(|(id, at)| GrantRevocation { id, at })
                .collect(),
        },
        sig: did::encode_signature(&Signature::from_bytes(&[0; 64])),
    };
    let (key, _) = record.validate()?;
    let mut document = record.as_value()?;
    if canonical::serialize(&document)?.len() > MAX_BYTES {
        return Err("size");
    }
    let message = canonical::signing_string(DOMAIN, &document, "sig")?;
    let signature = did::sign(&key, message.as_bytes(), sign)?;
    record.sig = did::encode_signature(&signature);
    document["sig"] = json!(record.sig);
    let digest = did::sha256(canonical::serialize(&document)?.as_bytes());
    Ok(State { record, digest })
}

/// Convert signed device revocations to a separately signed mistsign document.
pub fn revocation_document(
    state: &State,
    sign: impl FnOnce(&[u8]) -> Vec<u8>,
) -> Result<(String, Value)> {
    if state.revocations().devices.is_empty() {
        return Err("empty");
    }
    let entries = state
        .revocations()
        .devices
        .iter()
        .map(|entry| Ok(json!({"leaf": entry.did, "revokedAt": timestamp(entry.at)?})))
        .collect::<Result<Vec<_>>>()?;
    let mut document = json!({
        "type": "tc-sign:revocation",
        "v": 1,
        "fromId": state.root(),
        "issuedAt": timestamp(state.timestamp())?,
        "revoked": entries,
    });
    let message = canonical::signing_string("", &document, "signature")?;
    let key = did::verifying_key(state.root())?;
    let signature = did::sign(&key, message.as_bytes(), sign)?;
    document["signature"] = json!(did::encode_signature(&signature));
    Ok((message, document))
}

fn timestamp(ms: i64) -> Result<String> {
    let is_leap = |year| year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let mut days = ms / DAY;
    let cycles = days / 146_097;
    let mut year = 1970 + cycles * 400;
    days %= 146_097;
    while days >= 365 + i64::from(is_leap(year)) {
        days -= 365 + i64::from(is_leap(year));
        year += 1;
    }
    if year > 9999 {
        return Err("time");
    }
    let months = [
        31,
        28 + i64::from(is_leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let mut month = 1;
    for length in months {
        if days < length {
            break;
        }
        days -= length;
        month += 1;
    }
    let day = days + 1;
    let hour = ms / 3_600_000 % 24;
    let minute = ms / 60_000 % 60;
    let second = ms / 1000 % 60;
    let millis = ms % 1000;
    Ok(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z"
    ))
}
