//! Grants this identity issues to its devices (`mist_auth::grant`), their
//! record in `identity/grants.json`, and their renewal.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{Duration, Utc};
use mist_auth::grant::{self, BROWSER_DEFAULT, Grant, IssueParams, Purpose, Relationship};
use mist_auth::state::DeviceKind;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Identity;

const FILE: &str = "grants.json";
/// Upper bound on stored grants; issuing fails rather than dropping live ones.
const MAX_STORED: usize = 1000;
const TICK: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub(crate) grant: Value,
    /// Only the newest grant per (aud, use) is renewed.
    pub(crate) renewable: bool,
    /// False while a renewed grant still has to reach its device.
    pub(crate) delivered: bool,
    pub(crate) revoked_at: Option<i64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    v: u8,
    grants: Vec<Entry>,
}

/// The fields of a stored grant that this module reads.
pub(crate) struct View<'a> {
    pub(crate) id: &'a str,
    pub(crate) aud: &'a str,
    pub(crate) purpose: Purpose,
    pub(crate) nbf: i64,
    pub(crate) exp: i64,
}

impl Entry {
    pub(crate) fn view(&self) -> Option<View<'_>> {
        Some(View {
            id: self.grant["id"].as_str()?,
            aud: self.grant["aud"].as_str()?,
            purpose: self.grant["use"].as_str()?.parse().ok()?,
            nbf: self.grant["nbf"].as_i64()?,
            exp: self.grant["exp"].as_i64()?,
        })
    }
}

/// Signatures and agreements stay checkable after expiry, and are never
/// renewed without the user asking.
fn long_lived(purpose: Purpose) -> bool {
    matches!(purpose, Purpose::FileSign | Purpose::Agreement)
}

fn lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn path() -> Result<PathBuf> {
    Ok(super::identity_dir()?.join(FILE))
}

fn load_from(path: &Path) -> Result<Vec<Entry>> {
    let Some(file) = crate::statefile::read_optional_json::<File>(path)? else {
        return Ok(Vec::new());
    };
    if file.v != 1 || file.grants.iter().any(|e| e.view().is_none()) {
        bail!("{FILE} is damaged or from a newer version; refusing to use it");
    }
    Ok(file.grants)
}

pub(crate) fn load() -> Result<Vec<Entry>> {
    load_from(&path()?)
}

fn save_to(path: &Path, grants: Vec<Entry>) -> Result<()> {
    let file = File { v: 1, grants };
    crate::statefile::write_private(path, &serde_json::to_vec_pretty(&file)?)
        .with_context(|| format!("writing {FILE}"))
}

/// Appends `new`, retiring older grants of the same (aud, use) from renewal.
fn record_in(path: &Path, new: Vec<Entry>, now: i64) -> Result<()> {
    let _guard = lock();
    let mut grants = load_from(path)?;
    grants.retain(|e| {
        e.view()
            .is_some_and(|v| v.exp > now || long_lived(v.purpose))
    });
    for entry in &new {
        let added = entry.view().context("issued grant is incomplete")?;
        for old in &mut grants {
            if old
                .view()
                .is_some_and(|v| v.aud == added.aud && v.purpose == added.purpose)
            {
                old.renewable = false;
                old.delivered = true;
            }
        }
    }
    grants.extend(new);
    if grants.len() > MAX_STORED {
        bail!("too many grants are stored ({MAX_STORED}); wait for some to expire");
    }
    save_to(path, grants)
}

fn random_id() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

/// A `device` grant for every action of `purpose` on every resource.
pub(crate) fn issue(
    identity: &Identity,
    leaf: &str,
    purpose: Purpose,
    lifetime_ms: i64,
    now: i64,
) -> Result<Grant> {
    grant::issue(
        IssueParams {
            id: &random_id(),
            issuer: identity.did(),
            audience: leaf,
            relationship: Relationship::Device,
            purpose,
            actions: purpose.actions(),
            resource: "*",
            nbf: now,
            exp: now + lifetime_ms,
            parent: None,
            verifiers: None,
            limit: None,
        },
        |message| identity.sign(message),
    )
    .map_err(|reason| anyhow!("could not issue a {} grant: {reason}", purpose.as_str()))
}

/// Parses use names, dropping duplicates. Unknown names are an error.
pub(crate) fn parse_uses(value: Option<&Value>) -> Result<Vec<Purpose>> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(BROWSER_DEFAULT.to_vec());
    };
    let mut uses = Vec::new();
    for name in value.as_array().context("`uses` must be an array")? {
        let name = name.as_str().context("`uses` must hold strings")?;
        let purpose: Purpose = name.parse().map_err(|_| anyhow!("unknown use {name:?}"))?;
        if !uses.contains(&purpose) {
            uses.push(purpose);
        }
    }
    if uses.is_empty() {
        bail!("`uses` is empty");
    }
    Ok(uses)
}

/// The lifetime for `purpose`: its default, or `requested` within its cap.
pub(crate) fn lifetime_ms(purpose: Purpose, requested: Option<Duration>) -> Result<i64> {
    let Some(requested) = requested else {
        return Ok(purpose.default_lifetime_ms());
    };
    let cap = purpose.max_lifetime_ms();
    let requested = requested.num_milliseconds();
    if requested <= 0 || requested > cap {
        bail!(
            "ttl for {} must be positive and at most {} hours ({} days)",
            purpose.as_str(),
            cap / 3_600_000,
            cap / 86_400_000
        );
    }
    Ok(requested)
}

/// Issues one grant per use; nothing is issued if any lifetime is refused.
pub(crate) fn issue_all(
    identity: &Identity,
    leaf: &str,
    uses: &[Purpose],
    ttl: Option<Duration>,
    now: i64,
) -> Result<Vec<Grant>> {
    if leaf == identity.did() {
        bail!("cannot grant to this identity itself");
    }
    super::pubkey_from_did(leaf).context("leaf is not a well-formed Ed25519 did:key")?;
    let lifetimes = uses
        .iter()
        .map(|&purpose| Ok((purpose, lifetime_ms(purpose, ttl)?)))
        .collect::<Result<Vec<_>>>()?;
    lifetimes
        .into_iter()
        .map(|(purpose, lifetime)| issue(identity, leaf, purpose, lifetime, now))
        .collect()
}

/// Stores grants that are about to be handed to `leaf` and lists the device
/// in this identity's record.
pub(crate) fn commit(
    identity: &Identity,
    leaf: &str,
    grants: &[Grant],
    kind: DeviceKind,
) -> Result<()> {
    let entries = grants
        .iter()
        .map(|grant| Entry {
            grant: grant.as_json().clone(),
            renewable: true,
            delivered: true,
            revoked_at: None,
        })
        .collect();
    record_in(&path()?, entries, Utc::now().timestamp_millis())?;
    crate::auth_state::device_added(identity, leaf, kind)
}

/// Stops renewing every grant of `leaf`.
pub(crate) fn mark_revoked(leaf: &str, at: i64) -> Result<()> {
    let path = path()?;
    let _guard = lock();
    let mut grants = load_from(&path)?;
    let mut changed = false;
    for entry in &mut grants {
        if entry.view().is_some_and(|v| v.aud == leaf) {
            entry.revoked_at = Some(entry.revoked_at.map_or(at, |old| old.min(at)));
            changed = true;
        }
    }
    if changed {
        save_to(&path, grants)?;
    }
    Ok(())
}

/// Rows of `key.delegations` for stored grants.
pub(crate) fn rows(entries: &[Entry], now: i64) -> Vec<Value> {
    entries
        .iter()
        .filter_map(|e| {
            let v = e.view()?;
            Some(json!({
                "id": v.id, "use": v.purpose.as_str(), "aud": v.aud, "exp": v.exp,
                "expired": v.exp <= now, "revoked_at": e.revoked_at,
            }))
        })
        .collect()
}

/// Whether `entry` should be reissued now, and with which lifetime: once less
/// than half of it is left. Expired or revoked grants are never renewed.
pub(crate) fn renewal(entry: &Entry, now: i64, revoked: bool) -> Option<i64> {
    let v = entry.view()?;
    let lifetime = v.exp - v.nbf;
    let due = entry.renewable
        && !revoked
        && entry.revoked_at.is_none()
        && !long_lived(v.purpose)
        && now < v.exp
        && v.exp - now < lifetime / 2;
    due.then(|| lifetime.min(v.purpose.default_lifetime_ms()))
}

/// Whether the state records revoke this grant or its holder.
fn revoked_by_state(issuer: &str, v: &View<'_>) -> bool {
    crate::auth_state::blocked()
        || crate::auth_state::with(|states| {
            states.retired_at(issuer).is_some()
                || states.retired_at(v.aud).is_some()
                || states.root(issuer).is_some_and(|root| {
                    root.revocation_overflow()
                        || root.revoked_device_at(v.aud).is_some()
                        || root.revoked_grant_at(v.id).is_some()
                })
        })
}

fn renew_due(path: &Path, identity: &Identity, now: i64) -> Result<()> {
    let mut renewed = Vec::new();
    for entry in load_from(path)? {
        let Some(v) = entry.view() else { continue };
        // Grants of a previous identity of this machine are left alone.
        if entry.grant["iss"] != identity.did() {
            continue;
        }
        let Some(lifetime) = renewal(&entry, now, revoked_by_state(identity.did(), &v)) else {
            continue;
        };
        let grant = issue(identity, v.aud, v.purpose, lifetime, now)?;
        renewed.push(Entry {
            grant: grant.as_json().clone(),
            renewable: true,
            delivered: false,
            revoked_at: None,
        });
    }
    if renewed.is_empty() {
        return Ok(());
    }
    record_in(path, renewed, now)
}

/// Sends renewed grants to devices that are authenticated right now; the rest
/// is retried on the next tick.
async fn deliver(path: &Path, identity: &Identity) -> Result<()> {
    let now = Utc::now().timestamp_millis();
    let pending: Vec<Entry> = load_from(path)?
        .into_iter()
        .filter(|e| {
            !e.delivered
                && e.revoked_at.is_none()
                && e.view()
                    .is_some_and(|v| v.exp > now && !revoked_by_state(identity.did(), &v))
        })
        .collect();
    if pending.is_empty() {
        return Ok(());
    }
    let mut sent: Vec<String> = Vec::new();
    for (room, node, did) in crate::net::peer_auth::verified_peers() {
        let mut ids = Vec::new();
        let mut grants = Vec::new();
        for entry in &pending {
            let Some(v) = entry.view() else { continue };
            if v.aud == did && !sent.iter().any(|id| id == v.id) {
                ids.push(v.id.to_string());
                grants.push(
                    mist_auth::canonical::serialize(&entry.grant)
                        .map_err(|reason| anyhow!("stored grant: {reason}"))?,
                );
            }
        }
        if grants.is_empty() {
            continue;
        }
        // Together: receivers limit how often a peer may send grants.
        match crate::auth_state::send_grants(&room, &node, &grants).await {
            Ok(()) => sent.extend(ids),
            Err(error) => tracing::debug!(%error, "could not deliver renewed grants"),
        }
    }
    if sent.is_empty() {
        return Ok(());
    }
    let _guard = lock();
    let mut grants = load_from(path)?;
    for entry in &mut grants {
        if entry
            .view()
            .is_some_and(|v| sent.iter().any(|id| id == v.id))
        {
            entry.delivered = true;
        }
    }
    save_to(path, grants)
}

async fn tick(identity: &Identity) -> Result<()> {
    let path = path()?;
    renew_due(&path, identity, Utc::now().timestamp_millis())?;
    deliver(&path, identity).await
}

/// Renews and delivers grants for as long as the daemon runs.
pub(crate) fn start(identity: Arc<Identity>, runtime: tokio::runtime::Handle) {
    runtime.spawn(async move {
        loop {
            if let Err(error) = tick(&identity).await {
                tracing::warn!(error = %format!("{error:#}"), "grant renewal failed");
            }
            tokio::time::sleep(TICK).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400_000;

    fn entry(purpose: Purpose, lifetime: i64) -> Entry {
        let (root, leaf) = (crate::identity::for_test(), crate::identity::for_test());
        let grant = issue(&root, leaf.did(), purpose, lifetime, 1_000_000).unwrap();
        Entry {
            grant: grant.as_json().clone(),
            renewable: true,
            delivered: true,
            revoked_at: None,
        }
    }

    #[test]
    fn renews_after_half_life_only() {
        let chat = entry(Purpose::Chat, 7 * DAY);
        let start = 1_000_000;
        assert_eq!(renewal(&chat, start + 3 * DAY, false), None);
        assert_eq!(renewal(&chat, start + 4 * DAY, false), Some(7 * DAY));
        assert_eq!(renewal(&chat, start + 7 * DAY, false), None);
        assert_eq!(renewal(&chat, start + 4 * DAY, true), None);
        for purpose in [Purpose::FileSign, Purpose::Agreement] {
            let e = entry(purpose, DAY);
            assert_eq!(renewal(&e, start + DAY * 3 / 4, false), None);
        }
        let short = entry(Purpose::Ai, DAY);
        assert_eq!(renewal(&short, start + DAY * 3 / 4, false), Some(DAY));
    }

    #[test]
    fn lifetimes_respect_the_cap_of_each_use() {
        let tunnel = lifetime_ms(Purpose::Tunnel, Some(Duration::days(2))).unwrap_err();
        assert!(tunnel.to_string().contains("24 hours"));
        assert!(lifetime_ms(Purpose::Chat, Some(Duration::days(15))).is_err());
        assert_eq!(lifetime_ms(Purpose::Chat, None).unwrap(), 7 * DAY);
        let root = crate::identity::for_test();
        assert!(issue_all(&root, root.did(), &BROWSER_DEFAULT, None, 0).is_err());
        assert!(parse_uses(Some(&json!(["nope"]))).is_err());
        assert_eq!(parse_uses(None).unwrap(), BROWSER_DEFAULT);
    }

    #[test]
    fn a_damaged_file_is_an_error_and_is_kept() {
        let path = std::env::temp_dir().join(format!("mistl-grants-{}.json", random_id()));
        std::fs::write(&path, b"{broken").unwrap();
        assert!(record_in(&path, vec![entry(Purpose::Chat, DAY)], 0).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{broken");
        std::fs::remove_file(&path).unwrap();

        record_in(&path, vec![entry(Purpose::Chat, DAY)], 0).unwrap();
        assert_eq!(load_from(&path).unwrap().len(), 1);
        std::fs::remove_file(&path).unwrap();
    }
}
