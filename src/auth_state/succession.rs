//! Spare root keys and taking over from an earlier root.

use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use mist_auth::state::{Device, RootState, State};
use serde_json::{Value, json};

use super::storage::{Pending, effective_devices};
use super::{Service, now, service};
use crate::identity::Identity;

/// What taking over from a root would affect.
pub(crate) struct Takeover {
    pub(crate) devices: Vec<Value>,
    pub(crate) warnings: Vec<String>,
}

/// Whether a `next` commitment may still be made for `own`.
pub(crate) fn check_can_commit(own: &str) -> Result<()> {
    let svc = service();
    svc.available()?;
    let root = svc.store.signed.root(own);
    ensure!(
        root.and_then(RootState::latest)
            .and_then(State::next)
            .is_none()
            && svc
                .store
                .local
                .get(own)
                .is_none_or(|local| local.queued.next.is_none()),
        "a spare key is already set"
    );
    ensure!(
        root.is_none_or(|root| root.conflict_evidence().is_none() && !root.revocation_overflow()),
        "own state records conflict or are over their limit"
    );
    ensure!(
        svc.store.signed.retired_at(own).is_none(),
        "this identity has a successor"
    );
    Ok(())
}

pub(crate) fn commit_next(identity: &Identity, next: &str) -> Result<()> {
    let mut svc = service();
    svc.available()?;
    let now = now();
    if svc.store.set_next(identity, next, now)? {
        svc.distribute_at = Some(now);
    }
    Ok(())
}

pub(crate) fn predecessor_of(own: &str) -> Option<String> {
    let svc = service();
    let pred = svc.store.signed.root(own)?.latest()?.predecessor()?;
    Some(pred.root.clone())
}

fn listed(svc: &Service, root: &str) -> Vec<Device> {
    let stored = svc.store.signed.root(root);
    let empty = Pending::default();
    let queued = svc.store.local.get(root).map_or(&empty, |l| &l.queued);
    effective_devices(stored.and_then(RootState::latest), queued, stored)
}

/// Checks that `spare` may take over from `previous`.
pub(crate) fn takeover(spare: &str, previous: &str) -> Result<Takeover> {
    ensure!(
        spare != previous,
        "the spare key is the previous root itself"
    );
    let svc = service();
    svc.available()?;
    let mut warnings = Vec::new();
    let stored = svc.store.signed.root(previous);
    match stored.filter(|root| root.latest().is_some()) {
        Some(root) => ensure!(
            root.commits_to(spare),
            "the records of the previous root do not name this spare key"
        ),
        None => warnings.push(
            "No record of the previous root is here: check its DID carefully. Others accept the takeover only if they know this spare key."
                .to_owned(),
        ),
    }
    let mut known: BTreeMap<String, Option<Device>> = BTreeMap::new();
    if let Some(root) = stored {
        known.extend(root.revoked_devices().keys().map(|did| (did.clone(), None)));
    }
    if let Some(local) = svc.store.local.get(previous) {
        for (did, device) in &local.devices {
            known.insert(did.clone(), Some(device.clone()));
        }
    }
    for device in listed(&svc, previous) {
        known.insert(device.did.clone(), Some(device));
    }
    let devices = known
        .into_iter()
        .map(|(did, device)| {
            json!({
                "did": did,
                "kind": device.as_ref().map(|d| d.kind),
                "added": device.as_ref().map(|d| d.added),
                "revoked": stored.and_then(|root| root.revoked_device_at(&did)),
            })
        })
        .collect();
    Ok(Takeover { devices, warnings })
}

/// Saves the first record of `spare`. Returns the takeover time in it.
pub(crate) fn issue_succession(spare: &Identity, previous: &str, at: Option<i64>) -> Result<i64> {
    let mut svc = service();
    svc.available()?;
    let now = now();
    let at = svc.store.succeed(spare, previous, at.unwrap_or(now), now)?;
    svc.distribute_at = Some(now);
    Ok(at)
}

/// Devices of the predecessor of `own` that are not revoked there, and those of `own`.
pub(crate) fn restorable(own: &str) -> Result<(Vec<Device>, Vec<Device>)> {
    let previous = predecessor_of(own).context("this identity did not take over from another")?;
    let svc = service();
    svc.available()?;
    Ok((listed(&svc, &previous), listed(&svc, own)))
}
