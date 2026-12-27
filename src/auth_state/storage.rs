//! The durable signed store and identity-scoped changes awaiting a sequence.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use mist_auth::canonical::MAX_INTEGER;
use mist_auth::did;
use mist_auth::state::{
    self, Device, DeviceKind, DeviceRevocation, GrantRevocation, Revocations, RootState, State,
    StateChanges, StateSnapshot, StateStore,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::identity::Identity;
use crate::statefile;

pub(super) const FILE: &str = "auth-state/records.json";
pub(super) const REPAIR: &str = "If a newer mistl wrote the file, install that version or a later one again. \
     Restore auth-state/records.json from a backup only if it is the newest copy: \
     an older one brings revoked devices back. Then restart the daemon.";
pub(super) const ISSUE_INTERVAL: i64 = 60_000;
const REFRESH_INTERVAL: i64 = 6 * 60 * 60 * 1000;
const CLOCK_SKEW: i64 = 300_000;

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LocalRoot {
    pub(super) queued: Pending,
    pub(super) devices: BTreeMap<String, Device>,
    pub(super) imported_revocations: bool,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pending {
    pub(super) devices: BTreeMap<String, Device>,
    pub(super) revoked_devices: BTreeMap<String, i64>,
    pub(super) revoked_grants: BTreeMap<String, i64>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub(super) next: Option<String>,
}

impl Pending {
    pub(super) fn is_empty(&self) -> bool {
        self.devices.is_empty()
            && self.revoked_devices.is_empty()
            && self.revoked_grants.is_empty()
            && self.next.is_none()
    }

    fn needs_record(&self) -> bool {
        !self.devices.is_empty()
            || !self.revoked_devices.is_empty()
            || !self.revoked_grants.is_empty()
    }

    fn revocations(&self) -> Revocations {
        effective_revocations(None, self)
    }

    fn validate(&self, root: &str) -> Result<()> {
        ensure!(self.devices.len() <= state::MAX_DEVICES, "device limit");
        ensure!(
            self.revoked_devices.len() <= state::MAX_DEVICE_REVOCATIONS
                && self.revoked_grants.len() <= state::MAX_GRANT_REVOCATIONS,
            "revocation limit reached; use a successor root"
        );
        ensure!(
            self.next.as_ref().is_none_or(|next| lower_hex(next, 64))
                && self.devices.iter().all(|(did, device)| {
                    did == &device.did && valid_device(root, did) && valid_time(device.added)
                })
                && self.revoked_devices.iter().all(|(did, at)| {
                    valid_device(root, did) && valid_time(*at) && !self.devices.contains_key(did)
                })
                && self
                    .revoked_grants
                    .iter()
                    .all(|(id, at)| lower_hex(id, 32) && valid_time(*at)),
            "invalid queued state"
        );
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    version: u8,
    signed: StateSnapshot,
    local: BTreeMap<String, LocalRoot>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct File {
    payload: Payload,
    checksum: String,
}

impl Payload {
    fn checksum(&self) -> Result<String> {
        Ok(hex::encode(Sha256::digest(serde_json::to_vec(self)?)))
    }
}

#[derive(Default)]
pub(super) struct Store {
    path: Option<PathBuf>,
    fault: Option<String>,
    checksum: Option<String>,
    pub(super) signed: StateStore,
    pub(super) local: BTreeMap<String, LocalRoot>,
}

impl Store {
    pub(super) fn open(data: &Path) -> Self {
        let path = data.join(FILE);
        match Self::read(&path) {
            Ok(mut store) => {
                store.path = Some(path);
                store
            }
            Err(error) => {
                let mut store = Self::default();
                store.fail(&error);
                store
            }
        }
    }

    fn read(path: &Path) -> Result<Self> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => ensure!(meta.is_file(), "records path is not a regular file"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error).context("inspecting records file"),
        }
        let bytes = std::fs::read(path).context("reading records file")?;
        let document = mist_auth::canonical::parse(&bytes)
            .map_err(anyhow::Error::msg)
            .context("parsing records file")?;
        let File { checksum, payload } =
            serde_json::from_value(document).context("decoding records file")?;
        ensure!(
            payload.version == 1 && payload.checksum()? == checksum,
            "records checksum or version is invalid"
        );
        let mut signed = StateStore::restore(payload.signed)
            .map_err(|error| anyhow::anyhow!("restoring signed records: {error}"))?;
        ensure!(
            payload.local.len() <= state::MAX_ROOTS,
            "too many local roots"
        );
        for (root, local) in &payload.local {
            did::verifying_key(root).map_err(anyhow::Error::msg)?;
            local.queued.validate(root)?;
            ensure!(
                (local.queued.revoked_devices.is_empty() && local.queued.revoked_grants.is_empty())
                    || signed.root(root).and_then(RootState::latest).is_some(),
                "queued revocations have no signed root"
            );
            signed.set_pending_revocations(root, local.queued.revocations());
            ensure!(
                local.devices.iter().all(|(did, device)| {
                    did == &device.did && valid_device(root, did) && valid_time(device.added)
                }),
                "invalid local device history"
            );
        }
        statefile::restrict_existing(path);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path)?.permissions().mode() & 0o777;
            ensure!(mode == 0o600, "records file must have mode 0600");
        }
        Ok(Self {
            signed,
            local: payload.local,
            checksum: Some(checksum),
            ..Self::default()
        })
    }

    pub(super) fn fault(&self) -> Option<&str> {
        self.fault.as_deref()
    }

    pub(super) fn available(&self) -> Result<()> {
        if let Some(fault) = self.fault() {
            anyhow::bail!("{fault}");
        }
        Ok(())
    }

    pub(super) fn fail(&mut self, error: &anyhow::Error) {
        if self.fault.is_none() {
            let warning = format!("Authentication state is blocked: {error:#}. {REPAIR}");
            tracing::warn!("{warning}");
            self.fault = Some(warning);
        }
    }

    pub(super) fn save(&mut self) -> Result<()> {
        self.available()?;
        let result = self.write();
        if let Err(error) = &result {
            self.fail(error);
        }
        result
    }

    fn write(&mut self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let payload = Payload {
            version: 1,
            signed: self.signed.snapshot().map_err(anyhow::Error::msg)?,
            local: self.local.clone(),
        };
        let checksum = payload.checksum()?;
        if self.checksum.as_ref() == Some(&checksum) {
            return Ok(());
        }
        let file = File { payload, checksum };
        statefile::write_private(path, &serde_json::to_vec(&file)?)?;
        self.checksum = Some(file.checksum);
        Ok(())
    }

    pub(super) fn issue_due(&mut self, identity: &Identity, now: i64) -> Result<bool> {
        self.change(identity, now, |_, _| Ok(false))
    }

    pub(super) fn change(
        &mut self,
        identity: &Identity,
        now: i64,
        update: impl FnOnce(&mut LocalRoot, Option<&RootState>) -> Result<bool>,
    ) -> Result<bool> {
        self.available()?;
        let root = identity.did();
        let stored = self.signed.root(root);
        let latest = stored.and_then(RootState::latest);
        let mut local = self.local.get(root).cloned().unwrap_or_default();
        let changed = update(&mut local, stored)?;
        local.queued.validate(root)?;
        let devices = effective_devices(latest, &local.queued, stored);
        ensure!(devices.len() <= state::MAX_DEVICES, "device limit reached");
        let revoked = effective_revocations(stored, &local.queued);
        let due = latest.map_or_else(
            || local.queued.needs_record(),
            |previous| {
                let elapsed = now.saturating_sub(previous.timestamp());
                elapsed >= ISSUE_INTERVAL
                    && (!local.queued.is_empty()
                        || (!devices.is_empty() && elapsed >= REFRESH_INTERVAL))
            },
        );
        let can_issue = stored.is_none_or(|stored| {
            stored.conflict_evidence().is_none() && !stored.revocation_overflow()
        }) && self.signed.retired_at(root).is_none();
        let issued = due && can_issue;
        if changed || issued {
            ensure!(
                revoked.devices.len() <= state::MAX_DEVICE_REVOCATIONS
                    && revoked.grants.len() <= state::MAX_GRANT_REVOCATIONS,
                "revocation limit reached; use a successor root"
            );
        }
        if issued {
            let next = local
                .queued
                .next
                .as_deref()
                .or_else(|| latest.and_then(State::next));
            let record = state::issue(
                latest,
                StateChanges {
                    root,
                    next,
                    predecessor: None,
                    devices: &devices,
                    revocations: &revoked,
                },
                now,
                |bytes| identity.sign(bytes),
            )
            .map_err(|error| anyhow::anyhow!("issuing state record: {error}"))?;
            let raw = record.to_json().map_err(anyhow::Error::msg)?;
            self.signed
                .ingest(raw.as_bytes(), &[root], now)
                .map_err(anyhow::Error::msg)?;
            local.queued = Pending::default();
            remember_devices(&mut local, &devices);
        }
        if changed || issued {
            self.signed
                .set_pending_revocations(root, local.queued.revocations());
            self.local.insert(root.to_owned(), local);
            self.save()?;
        }
        Ok(issued)
    }

    pub(super) fn device_added(
        &mut self,
        identity: &Identity,
        did: &str,
        kind: DeviceKind,
        now: i64,
    ) -> Result<bool> {
        ensure!(valid_device(identity.did(), did), "invalid device DID");
        ensure!(
            self.signed.retired_at(identity.did()).is_none(),
            "this identity has a successor"
        );
        self.change(identity, now, |local, stored| {
            ensure!(
                stored.is_none_or(|stored| stored.conflict_evidence().is_none()),
                "own state records conflict; device was not added"
            );
            ensure!(
                !local.queued.revoked_devices.contains_key(did)
                    && stored.is_none_or(|root| root.revoked_device_at(did).is_none()),
                "this device was revoked"
            );
            if let Some(existing) = local.queued.devices.get(did).or_else(|| {
                stored
                    .and_then(RootState::latest)?
                    .devices()
                    .iter()
                    .find(|device| device.did == did)
            }) {
                ensure!(existing.kind == kind, "device already has a different kind");
                return Ok(false);
            }
            let device = Device {
                did: did.to_owned(),
                kind,
                added: now,
            };
            local.queued.devices.insert(did.to_owned(), device);
            Ok(true)
        })
    }

    pub(super) fn revoke_devices(
        &mut self,
        identity: &Identity,
        entries: impl IntoIterator<Item = (String, i64)>,
        imported: bool,
        now: i64,
    ) -> Result<bool> {
        self.change(identity, now, |local, stored| {
            if imported && local.imported_revocations {
                return Ok(false);
            }
            let mut changed = imported;
            for (did, at) in entries {
                ensure!(
                    valid_device(identity.did(), &did) && valid_time(at) && at <= now + CLOCK_SKEW,
                    "invalid device DID or revocation time"
                );
                if let Some(device) = local.queued.devices.remove(&did) {
                    remember_devices(local, &[device]);
                }
                if stored
                    .and_then(|root| root.revoked_device_at(&did))
                    .is_none_or(|old| at < old)
                {
                    changed |= earliest(&mut local.queued.revoked_devices, &did, at);
                }
            }
            local.imported_revocations |= imported;
            Ok(changed)
        })
    }

    pub(super) fn revoke_grants(
        &mut self,
        identity: &Identity,
        ids: &[String],
        now: i64,
    ) -> Result<bool> {
        self.change(identity, now, |local, stored| {
            let mut changed = false;
            for id in ids {
                ensure!(lower_hex(id, 32), "invalid grant ID");
                if stored
                    .and_then(|root| root.revoked_grant_at(id))
                    .is_none_or(|old| now < old)
                {
                    changed |= earliest(&mut local.queued.revoked_grants, id, now);
                }
            }
            Ok(changed)
        })
    }

    /// Signs and saves the first record of `identity` as the successor of
    /// `previous`. A saved one is reused: a second seq 1 would be a conflict.
    pub(super) fn succeed(
        &mut self,
        identity: &Identity,
        previous: &str,
        at: i64,
        now: i64,
    ) -> Result<i64> {
        self.available()?;
        let root = identity.did();
        if let Some(latest) = self.signed.root(root).and_then(RootState::latest) {
            let pred = latest.predecessor().filter(|pred| pred.root == previous);
            return Ok(pred.context("this key already has records of its own")?.at);
        }
        ensure!(valid_time(at) && at <= now, "invalid takeover time");
        let predecessor = state::Predecessor {
            root: previous.to_owned(),
            at,
        };
        let record = state::issue(
            None,
            StateChanges {
                root,
                next: None,
                predecessor: Some(&predecessor),
                devices: &[],
                revocations: &Revocations::default(),
            },
            now,
            |bytes| identity.sign(bytes),
        )
        .map_err(|error| anyhow::anyhow!("issuing state record: {error}"))?;
        let raw = record.to_json().map_err(anyhow::Error::msg)?;
        self.signed
            .ingest(raw.as_bytes(), &[root], now)
            .map_err(anyhow::Error::msg)?;
        self.save()?;
        Ok(at)
    }

    pub(super) fn set_next(&mut self, identity: &Identity, next: &str, now: i64) -> Result<bool> {
        ensure!(next != identity.did(), "successor must be a different DID");
        ensure!(
            self.signed.retired_at(identity.did()).is_none(),
            "this identity has a successor"
        );
        let commitment = state::successor_commitment(next).map_err(anyhow::Error::msg)?;
        self.change(identity, now, |local, stored| {
            ensure!(
                stored.is_none_or(|root| root.conflict_evidence().is_none()),
                "own state records conflict"
            );
            if let Some(existing) = local
                .queued
                .next
                .as_deref()
                .or_else(|| stored.and_then(RootState::latest).and_then(State::next))
            {
                ensure!(
                    existing == commitment,
                    "next root commitment is already set"
                );
                return Ok(false);
            }
            local.queued.next = Some(commitment);
            Ok(true)
        })
    }
}

pub(super) fn remember_devices(local: &mut LocalRoot, devices: &[Device]) {
    for device in devices {
        let old = local
            .devices
            .entry(device.did.clone())
            .or_insert_with(|| device.clone());
        if device.added < old.added {
            *old = device.clone();
        }
    }
}

pub(super) fn effective_devices(
    latest: Option<&State>,
    pending: &Pending,
    root: Option<&RootState>,
) -> Vec<Device> {
    let mut devices: BTreeMap<_, _> = latest
        .into_iter()
        .flat_map(State::devices)
        .map(|device| (&device.did, device))
        .collect();
    for (did, device) in &pending.devices {
        devices.entry(did).or_insert(device);
    }
    devices
        .into_iter()
        .filter(|&(did, _)| {
            !pending.revoked_devices.contains_key(did)
                && root.is_none_or(|root| root.revoked_device_at(did).is_none())
        })
        .map(|(_, device)| device.clone())
        .collect()
}

pub(super) fn effective_revocations(root: Option<&RootState>, queued: &Pending) -> Revocations {
    let mut devices = root.map_or_else(BTreeMap::new, |root| root.revoked_devices().clone());
    let mut grants = root.map_or_else(BTreeMap::new, |root| root.revoked_grants().clone());
    for (did, &at) in &queued.revoked_devices {
        earliest(&mut devices, did, at);
    }
    for (id, &at) in &queued.revoked_grants {
        earliest(&mut grants, id, at);
    }
    Revocations {
        devices: devices
            .into_iter()
            .map(|(did, at)| DeviceRevocation { did, at })
            .collect(),
        grants: grants
            .into_iter()
            .map(|(id, at)| GrantRevocation { id, at })
            .collect(),
    }
}

pub(super) fn earliest(map: &mut BTreeMap<String, i64>, id: &str, at: i64) -> bool {
    if map.get(id).is_some_and(|old| *old <= at) {
        return false;
    }
    map.insert(id.to_owned(), at);
    true
}

fn valid_device(root: &str, did: &str) -> bool {
    did != root && did::verifying_key(did).is_ok()
}

fn valid_time(at: i64) -> bool {
    (0..=MAX_INTEGER).contains(&at)
}

pub(super) fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}
