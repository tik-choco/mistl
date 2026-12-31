//! Grants this identity issues to its devices (`mist_auth::grant`), their
//! record in `identity/grants.json`, and their renewal.
//!
//! A replacement is issued only while its device is on an authenticated
//! session, and counts from the last grant handed over. A device that stays
//! away therefore cannot collect renewals made in the meantime.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{Duration, Utc};
use mist_auth::grant::{self, BROWSER_DEFAULT, Grant, IssueParams, Purpose, Relationship};
use mist_auth::state::DeviceKind;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::Identity;
use crate::net::session::AuthenticatedPeer;

const FILE: &str = "grants.json";
/// The published form, fixed since v0.4.0-beta.4. Any change to [`File`] or
/// [`Entry`], an added field too, needs a new version that is read next to
/// this one. See "Version of `identity/grants.json`" in docs/compatibility.md.
const VERSION: u64 = 1;
/// Upper bound on stored grants; issuing fails rather than dropping live ones.
const MAX_STORED: usize = 1000;
const TICK: std::time::Duration = std::time::Duration::from_secs(60);
/// How long after its expiry a grant can still bring its device back.
const RECOVERY_MS: i64 = 30 * 86_400_000;

/// Limit on issuing to one device within [`ATTEMPT_WINDOW_MS`].
const MAX_ATTEMPTS: usize = 3;
const ATTEMPT_WINDOW_MS: i64 = 60_000;

const fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub(crate) grant: Value,
    /// Only the newest grant per (aud, use) is replaced.
    pub(crate) renewable: bool,
    /// False until a replacement was sent to its device.
    pub(crate) delivered: bool,
    pub(crate) revoked_at: Option<i64>,
    /// Whether the user chose the lifetime. Records without this field may
    /// hold a chosen one, so they count as chosen.
    #[serde(default = "yes")]
    pub(crate) lifetime_chosen: bool,
    /// When this device last came back after its grant had expired.
    #[serde(default)]
    pub(crate) restored_at: Option<i64>,
    /// A first grant still waiting for its device; sent once it connects.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) first: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    v: u64,
    grants: Vec<Entry>,
}

/// Read before the rest, whose fields depend on it.
#[derive(Deserialize)]
struct Header {
    v: u64,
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

/// What a stored grant calls for while its device is connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reissue {
    /// Less than half of the lifetime is left.
    Renew,
    /// It expired up to [`RECOVERY_MS`] ago.
    Restore,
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
    let Some(bytes) = crate::statefile::read_optional_file(path)? else {
        return Ok(Vec::new());
    };
    let damaged = || format!("{FILE} is damaged; refusing to use it");
    let Header { v } = serde_json::from_slice(&bytes).with_context(damaged)?;
    if v != VERSION {
        bail!(
            "{FILE} has version {v}, but this mistl only reads version {VERSION}; if a newer \
             mistl wrote it, install that version or a later one"
        );
    }
    let file: File = serde_json::from_slice(&bytes).with_context(damaged)?;
    if file.grants.iter().any(|e| e.view().is_none()) {
        bail!(damaged());
    }
    Ok(file.grants)
}

pub(crate) fn load() -> Result<Vec<Entry>> {
    load_from(&path()?)
}

fn save_to(path: &Path, grants: Vec<Entry>) -> Result<()> {
    let file = File { v: VERSION, grants };
    crate::statefile::write_private(path, &serde_json::to_vec_pretty(&file)?)
        .with_context(|| format!("writing {FILE}"))
}

/// Whether `entry` is still worth storing: until it expires, and for the
/// newest one handed over, until it can no longer bring its device back.
fn keep(entry: &Entry, now: i64) -> bool {
    entry.view().is_some_and(|v| {
        long_lived(v.purpose)
            || now < v.exp
            || (entry.renewable && entry.delivered && now <= v.exp + RECOVERY_MS)
    })
}

/// Appends `new`, retiring older grants of the same (iss, aud, use).
fn record_in(path: &Path, new: Vec<Entry>, now: i64) -> Result<()> {
    let _guard = lock();
    let mut grants = load_from(path)?;
    grants.retain(|e| keep(e, now));
    for entry in &new {
        for old in &mut grants {
            if same_slot(old, entry) {
                old.renewable = false;
            }
        }
    }
    grants.extend(new);
    if grants.len() > MAX_STORED {
        bail!("too many grants are stored ({MAX_STORED}); wait for some to expire");
    }
    save_to(path, grants)
}

fn same_slot(a: &Entry, b: &Entry) -> bool {
    ["iss", "aud", "use"]
        .iter()
        .all(|key| a.grant[key] == b.grant[key])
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
    lifetime_chosen: bool,
    kind: DeviceKind,
) -> Result<()> {
    commit_in(
        &path()?,
        identity,
        leaf,
        grants,
        lifetime_chosen,
        kind,
        false,
    )
}

/// [`commit`] into `path`; `first` keeps the grants until `leaf` connects.
pub(super) fn commit_in(
    path: &Path,
    identity: &Identity,
    leaf: &str,
    grants: &[Grant],
    lifetime_chosen: bool,
    kind: DeviceKind,
    first: bool,
) -> Result<()> {
    // First, so that a refused device leaves no grant to renew.
    crate::auth_state::device_added(identity, leaf, kind)?;
    let entries = grants
        .iter()
        .map(|grant| Entry {
            grant: grant.as_json().clone(),
            renewable: true,
            delivered: !first,
            revoked_at: None,
            lifetime_chosen,
            restored_at: None,
            first,
        })
        .collect();
    record_in(path, entries, Utc::now().timestamp_millis())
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
                "restored_at": e.restored_at,
            }))
        })
        .collect()
}

/// Whether `entry` calls for a replacement now, and with which lifetime.
/// Grants that were not handed over, or are revoked, never do.
fn due(entry: &Entry, now: i64) -> Option<(Reissue, i64)> {
    let v = entry.view()?;
    if !entry.renewable || !entry.delivered || entry.revoked_at.is_some() || long_lived(v.purpose) {
        return None;
    }
    let default = v.purpose.default_lifetime_ms();
    let lifetime = v.exp - v.nbf;
    if now < v.exp {
        let next = if entry.lifetime_chosen {
            lifetime.min(default)
        } else {
            default
        };
        return (v.exp - now < lifetime / 2).then_some((Reissue::Renew, next));
    }
    // Mistl only records `device` grants; another person's never comes back.
    let restorable = matches!(
        v.purpose,
        Purpose::Chat | Purpose::Profile | Purpose::Escrow
    ) && entry.grant["rel"] == "device"
        && !entry.lifetime_chosen
        && now <= v.exp + RECOVERY_MS;
    restorable.then_some((Reissue::Restore, default))
}

fn awaits_first(entry: &Entry, now: i64) -> bool {
    entry.first
        && !entry.delivered
        && entry.renewable
        && entry.revoked_at.is_none()
        && entry.view().is_some_and(|v| now < v.exp)
}

/// Issues what `leaf` is due and passes it to `send`, which must address an
/// authenticated session of `leaf`. Replacements are recorded before they are
/// sent, and only count as the last grant once `send` succeeded. Returns how
/// many were sent.
fn hand_over(
    path: &Path,
    identity: &Identity,
    leaf: &str,
    now: i64,
    send: impl FnOnce(&[String]) -> Result<()>,
) -> Result<usize> {
    let _guard = lock();
    let mut grants = load_from(path)?;
    // Replacements that never reached their device do not count.
    grants.retain(|e| (e.delivered || e.first) && keep(e, now));
    let mut replaced = Vec::new();
    let mut new = Vec::new();
    let mut waiting_first = Vec::new();
    for (index, entry) in grants.iter().enumerate() {
        // Grants of a previous identity of this machine are left alone.
        if entry.grant["iss"] != identity.did() || entry.grant["aud"] != leaf {
            continue;
        }
        if awaits_first(entry, now) {
            let v = entry.view().context("stored grant is incomplete")?;
            if crate::auth_state::may_reissue(identity.did(), leaf, v.id) {
                waiting_first.push(index);
            }
            continue;
        }
        let Some((kind, lifetime)) = due(entry, now) else {
            continue;
        };
        let v = entry.view().context("stored grant is incomplete")?;
        if !crate::auth_state::may_reissue(identity.did(), leaf, v.id) {
            continue;
        }
        let grant = issue(identity, leaf, v.purpose, lifetime, now)?;
        replaced.push(index);
        new.push(Entry {
            grant: grant.as_json().clone(),
            renewable: true,
            delivered: false,
            revoked_at: None,
            lifetime_chosen: entry.lifetime_chosen,
            restored_at: match kind {
                Reissue::Renew => entry.restored_at,
                Reissue::Restore => Some(now),
            },
            first: false,
        });
    }
    if new.is_empty() && waiting_first.is_empty() {
        return Ok(0);
    }
    let documents = waiting_first
        .iter()
        .map(|&index: &usize| &grants[index])
        .chain(&new)
        .map(|e| mist_auth::canonical::serialize(&e.grant))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|reason| anyhow!("issued grant: {reason}"))?;
    let first = grants.len();
    grants.extend(new);
    save_to(path, grants.clone())?;
    send(&documents)?;
    for index in replaced {
        grants[index].renewable = false;
    }
    for entry in &mut grants[first..] {
        entry.delivered = true;
    }
    for index in waiting_first {
        grants[index].delivered = true;
        grants[index].first = false;
    }
    save_to(path, grants)?;
    Ok(documents.len())
}

/// Whether `leaf` may be sent the vault codes of `own`: it was handed a full
/// `escrow` grant as our device that still counts, and is in good standing.
pub(crate) fn holds_vault_grant(own: &str, leaf: &str, now: i64) -> Result<bool> {
    Ok(vault_grant_in(&load()?, own, leaf, now))
}

fn vault_grant_in(entries: &[Entry], own: &str, leaf: &str, now: i64) -> bool {
    entries.iter().any(|e| {
        let actions = e.grant["act"].as_array().map_or(&[][..], Vec::as_slice);
        e.delivered
            && e.revoked_at.is_none()
            && e.grant["iss"] == own
            && e.grant["aud"] == leaf
            && e.grant["rel"] == "device"
            && ["par", "to", "lim"]
                .iter()
                .all(|k| e.grant.get(*k).is_none_or(Value::is_null))
            && e.grant["res"] == "*"
            && ["read", "write"]
                .iter()
                .all(|act| actions.iter().any(|a| a == act))
            && e.view().is_some_and(|v| {
                v.purpose == Purpose::Escrow
                    && (v.nbf..v.exp).contains(&now)
                    && crate::auth_state::may_reissue(own, leaf, v.id)
            })
    })
}

/// Longest lifetime of a reopened grant.
const REOPEN_LIFETIME_MS: i64 = 24 * 3_600_000;

/// The expired `tunnel` grant that may be reopened for `leaf`: the last one
/// handed over, while the device and the grant are in good standing.
fn reopenable<'a>(entries: &'a [Entry], own: &str, leaf: &str, now: i64) -> Option<&'a Entry> {
    let last = entries
        .iter()
        .filter(|e| {
            e.renewable
                && e.delivered
                && e.grant["iss"] == own
                && e.grant["aud"] == leaf
                && e.view().is_some_and(|v| v.purpose == Purpose::Tunnel)
        })
        .max_by_key(|e| e.view().map(|v| v.exp))?;
    let v = last.view()?;
    (last.revoked_at.is_none()
        && (v.exp..=v.exp + RECOVERY_MS).contains(&now)
        && crate::auth_state::may_reissue(own, leaf, v.id))
    .then_some(last)
}

/// What reopening would bring back.
#[derive(Debug, Clone)]
pub(crate) struct Scope {
    pub(crate) last_valid_at: i64,
    pub(crate) actions: Value,
    pub(crate) resource: Value,
    pub(crate) lifetime_ms: i64,
}

fn scope_in(path: &Path, own: &str, leaf: &str, now: i64) -> Result<Option<Scope>> {
    let entries = load_from(path)?;
    let Some(last) = reopenable(&entries, own, leaf, now) else {
        return Ok(None);
    };
    let v = last.view().context("stored grant is incomplete")?;
    Ok(Some(Scope {
        last_valid_at: v.exp,
        actions: last.grant["act"].clone(),
        resource: last.grant["res"].clone(),
        lifetime_ms: (v.exp - v.nbf).min(REOPEN_LIFETIME_MS),
    }))
}

pub(crate) fn reopen_scope(own: &str, leaf: &str, now: i64) -> Result<Option<Scope>> {
    scope_in(&path()?, own, leaf, now)
}

/// Issues the user-approved replacement of an expired `tunnel` grant and
/// passes it to `send`. `false` if the rules no longer allow it.
fn reopen_in(
    path: &Path,
    identity: &Identity,
    leaf: &str,
    now: i64,
    send: impl FnOnce(&[String]) -> Result<()>,
) -> Result<bool> {
    let _guard = lock();
    let mut grants = load_from(path)?;
    grants.retain(|e| e.delivered && keep(e, now));
    let Some(last) = reopenable(&grants, identity.did(), leaf, now) else {
        return Ok(false);
    };
    let stored = mist_auth::canonical::serialize(&last.grant)
        .map_err(|reason| anyhow!("stored grant: {reason}"))?;
    let old = grant::check_shape(stored.as_bytes())
        .map_err(|reason| anyhow!("stored grant: {reason}"))?;
    let link = &old.links()[0];
    let verifiers: Option<Vec<&str>> = link
        .verifiers
        .as_ref()
        .map(|list| list.iter().map(String::as_str).collect());
    let grant = grant::issue(
        IssueParams {
            id: &random_id(),
            issuer: identity.did(),
            audience: leaf,
            relationship: Relationship::Device,
            purpose: Purpose::Tunnel,
            actions: &link.actions.iter().map(String::as_str).collect::<Vec<_>>(),
            resource: &link.resource,
            nbf: now,
            exp: now + (link.exp - link.nbf).min(REOPEN_LIFETIME_MS),
            parent: None,
            verifiers: verifiers.as_deref(),
            limit: link.limit,
        },
        |message| identity.sign(message),
    )
    .map_err(|reason| anyhow!("could not issue a tunnel grant: {reason}"))?;
    let lifetime_chosen = last.lifetime_chosen;
    let document = mist_auth::canonical::serialize(grant.as_json())
        .map_err(|reason| anyhow!("issued grant: {reason}"))?;
    let index = grants.len();
    grants.push(Entry {
        grant: grant.as_json().clone(),
        renewable: true,
        delivered: false,
        revoked_at: None,
        lifetime_chosen,
        restored_at: Some(now),
        first: false,
    });
    save_to(path, grants.clone())?;
    // A revocation may have arrived meanwhile.
    if !crate::auth_state::may_reissue(identity.did(), leaf, &link.id) {
        return Ok(false);
    }
    send(&[document])?;
    let (older, new) = grants.split_at_mut(index);
    for old in older.iter_mut().filter(|old| same_slot(old, &new[0])) {
        old.renewable = false;
    }
    new[0].delivered = true;
    save_to(path, grants)?;
    Ok(true)
}

pub(crate) fn reopen(
    identity: &Identity,
    leaf: &str,
    now: i64,
    send: impl FnOnce(&[String]) -> Result<()>,
) -> Result<bool> {
    reopen_in(&path()?, identity, leaf, now, send)
}

/// How often grants were issued to each device lately. A device that keeps
/// reconnecting before they arrive must not cause ever more of them.
#[derive(Default)]
struct Attempts(HashMap<String, Vec<i64>>);

impl Attempts {
    fn take(&mut self, leaf: &str, now: i64) -> bool {
        self.0.retain(|_, times| {
            // A clock that was set back does not lock a device out.
            times.retain(|at| (*at..*at + ATTEMPT_WINDOW_MS).contains(&now));
            !times.is_empty()
        });
        let times = self.0.entry(leaf.to_string()).or_default();
        let allowed = times.len() < MAX_ATTEMPTS;
        if allowed {
            times.push(now);
        }
        allowed
    }
}

static ATTEMPTS: LazyLock<Mutex<Attempts>> = LazyLock::new(Mutex::default);

/// Devices of `identity` with a grant to replace now.
fn waiting(path: &Path, identity: &Identity, now: i64) -> Result<Vec<String>> {
    let mut leaves: Vec<String> = load_from(path)?
        .iter()
        .filter(|e| {
            e.grant["iss"] == identity.did() && (due(e, now).is_some() || awaits_first(e, now))
        })
        .filter_map(Entry::view)
        .filter(|v| crate::auth_state::may_reissue(identity.did(), v.aud, v.id))
        .map(|v| v.aud.to_string())
        .collect();
    leaves.sort_unstable();
    leaves.dedup();
    Ok(leaves)
}

/// Replaces the grants of `leaf`, which is on an authenticated session that
/// `send` writes to. Both the timer and a new session end up here.
fn renew(
    path: &Path,
    identity: &Identity,
    leaf: &str,
    now: i64,
    attempts: &Mutex<Attempts>,
    send: impl FnOnce(&[String]) -> Result<()>,
) -> Result<usize> {
    if !waiting(path, identity, now)?.iter().any(|did| did == leaf)
        || !attempts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take(leaf, now)
    {
        return Ok(0);
    }
    hand_over(path, identity, leaf, now, send)
}

fn renew_peer(identity: &Identity, peer: &AuthenticatedPeer) -> Result<usize> {
    // A joined mistl issues no device grants, renewals included.
    if super::join::ensure_can_issue().is_err() {
        return Ok(0);
    }
    let now = Utc::now().timestamp_millis();
    renew(&path()?, identity, peer.did(), now, &ATTEMPTS, |grants| {
        crate::auth_state::send_issued(peer, grants)
    })
}

async fn tick(identity: &Identity) -> Result<()> {
    let leaves = waiting(&path()?, identity, Utc::now().timestamp_millis())?;
    if leaves.is_empty() {
        return Ok(());
    }
    for (room, node, did) in crate::net::peer_auth::verified_peers() {
        if !leaves.contains(&did) {
            continue;
        }
        // `renew_peer` checks everything again: a session takes time to set up.
        let sent = match crate::auth_state::capability_peer(&room, &node).await {
            Ok(peer) => renew_peer(identity, &peer),
            Err(error) => Err(error),
        };
        if let Err(error) = sent {
            tracing::debug!(%error, "could not deliver renewed grants");
        }
    }
    Ok(())
}

/// Sessions to look at. When it is full, the timer picks the device up.
static CONNECTED: OnceLock<mpsc::Sender<AuthenticatedPeer>> = OnceLock::new();

/// Replaces the grants of a device right after its session was set up: the
/// person in front of it is waiting to be recognised again.
pub(crate) fn device_connected(peer: &AuthenticatedPeer) {
    if let Some(queue) = CONNECTED.get() {
        let _ = queue.try_send(peer.clone());
    }
}

/// Renews and delivers grants for as long as the daemon runs.
pub(crate) fn start(identity: Arc<Identity>, runtime: tokio::runtime::Handle) {
    let (queue, mut connected) = mpsc::channel::<AuthenticatedPeer>(64);
    if CONNECTED.set(queue).is_ok() {
        let identity = identity.clone();
        runtime.spawn(async move {
            while let Some(peer) = connected.recv().await {
                if let Err(error) = renew_peer(&identity, &peer) {
                    tracing::debug!(%error, "could not deliver renewed grants");
                }
            }
        });
    }
    runtime.spawn(async move {
        loop {
            if let Err(error) = tick(&identity).await {
                tracing::warn!(error = %format!("{error:#}"), "grant renewal failed");
            }
            tokio::time::sleep(TICK).await;
        }
    });
}

/// Restored grants survive a failed send and are then sent exactly once.
#[cfg(test)]
pub(super) fn assert_first_delivery(path: &Path, identity: &Identity, leaf: &str) {
    let now = Utc::now().timestamp_millis();
    let due = waiting(path, identity, now).unwrap();
    assert!(due.contains(&leaf.to_string()));
    assert!(hand_over(path, identity, leaf, now, |_| bail!("gone")).is_err());
    assert_eq!(hand_over(path, identity, leaf, now, |_| Ok(())).unwrap(), 4);
    assert_eq!(hand_over(path, identity, leaf, now, |_| Ok(())).unwrap(), 0);
    assert!(load_from(path).unwrap().iter().all(|e| e.delivered));
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400_000;

    const START: i64 = 1_000_000;

    struct Lab {
        path: PathBuf,
        root: Identity,
        leaf: Identity,
    }

    impl Drop for Lab {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    impl Lab {
        /// A device that was handed a grant for each of `uses` at `START`.
        fn new(uses: &[Purpose], ttl: Option<Duration>) -> Self {
            crate::auth_state::init_for_test();
            let lab = Self {
                path: std::env::temp_dir().join(format!("mistl-grants-{}.json", random_id())),
                root: crate::identity::for_test(),
                leaf: crate::identity::for_test(),
            };
            crate::auth_state::device_added(&lab.root, lab.leaf.did(), DeviceKind::Browser)
                .unwrap();
            let entries = issue_all(&lab.root, lab.leaf.did(), uses, ttl, START)
                .unwrap()
                .iter()
                .map(|grant| entry_of(grant, ttl.is_some()))
                .collect();
            record_in(&lab.path, entries, START).unwrap();
            lab
        }

        /// The uses and expiries that `leaf` gets when it connects at `now`.
        fn connect(&self, now: i64) -> Vec<(String, i64)> {
            self.connect_as(self.leaf.did(), now)
        }

        fn connect_as(&self, leaf: &str, now: i64) -> Vec<(String, i64)> {
            let mut got = Vec::new();
            hand_over(&self.path, &self.root, leaf, now, |documents| {
                for raw in documents {
                    let grant: Value = serde_json::from_str(raw).unwrap();
                    assert_eq!(grant["aud"], leaf);
                    assert_eq!(grant["nbf"], now);
                    let name = grant["use"].as_str().unwrap().to_string();
                    got.push((name, grant["exp"].as_i64().unwrap()));
                }
                Ok(())
            })
            .unwrap();
            got
        }
    }

    fn entry_of(grant: &Grant, lifetime_chosen: bool) -> Entry {
        Entry {
            grant: grant.as_json().clone(),
            renewable: true,
            delivered: true,
            revoked_at: None,
            lifetime_chosen,
            restored_at: None,
            first: false,
        }
    }

    fn entry(purpose: Purpose, lifetime: i64) -> Entry {
        let (root, leaf) = (crate::identity::for_test(), crate::identity::for_test());
        entry_of(
            &issue(&root, leaf.did(), purpose, lifetime, START).unwrap(),
            true,
        )
    }

    fn uses(got: &[(String, i64)]) -> Vec<&str> {
        got.iter().map(|(name, _)| name.as_str()).collect()
    }

    const ALL: [Purpose; 5] = [
        Purpose::Chat,
        Purpose::Profile,
        Purpose::Ai,
        Purpose::Escrow,
        Purpose::Tunnel,
    ];

    #[test]
    fn renews_after_half_life_only() {
        let renew = |lifetime| Some((Reissue::Renew, lifetime));
        let chat = entry(Purpose::Chat, 7 * DAY);
        assert_eq!(due(&chat, START + 3 * DAY), None);
        assert_eq!(due(&chat, START + 4 * DAY), renew(7 * DAY));
        assert_eq!(due(&chat, START + 7 * DAY), None);
        let mut open = chat.clone();
        open.lifetime_chosen = false;
        assert_eq!(due(&open, START + 4 * DAY), renew(14 * DAY));
        let mut revoked = chat.clone();
        revoked.revoked_at = Some(START);
        assert_eq!(due(&revoked, START + 4 * DAY), None);
        for purpose in [Purpose::FileSign, Purpose::Agreement] {
            let e = entry(purpose, DAY);
            assert_eq!(due(&e, START + DAY * 3 / 4), None);
        }
        let short = entry(Purpose::Ai, DAY);
        assert_eq!(due(&short, START + DAY * 3 / 4), renew(DAY));
    }

    /// The daemon keeps running (a connection of another device ticks it)
    /// while the device is away: only its last grant counts.
    #[test]
    fn an_absent_device_only_gets_some_uses_back_for_30_days() {
        for purpose in ALL {
            let restorable = matches!(purpose, Purpose::Chat | Purpose::Profile | Purpose::Escrow);
            let lifetime = purpose.default_lifetime_ms();
            let exp = START + lifetime;
            for (away, in_time) in [
                (29 * DAY, true),
                (30 * DAY, true),
                (30 * DAY + 1, false),
                (31 * DAY, false),
            ] {
                let lab = Lab::new(&[purpose], None);
                let other = crate::identity::for_test();
                let now = exp + away;
                for day in 1..(now - START) / DAY {
                    assert!(lab.connect_as(other.did(), START + day * DAY).is_empty());
                }
                let got = lab.connect(now);
                if restorable && in_time {
                    assert_eq!(got, [(purpose.as_str().to_string(), now + lifetime)]);
                    let rows = rows(&load_from(&lab.path).unwrap(), now);
                    assert!(rows.iter().any(|r| r["restored_at"] == now));
                    assert!(lab.connect(now + DAY).is_empty(), "restored once");
                } else {
                    assert!(got.is_empty(), "{away}: {got:?}");
                }
            }
        }
    }

    #[test]
    fn a_grant_to_another_person_does_not_come_back() {
        let mut e = entry(Purpose::Escrow, 7 * DAY);
        e.lifetime_chosen = false;
        let now = START + 8 * DAY;
        assert_eq!(due(&e, now), Some((Reissue::Restore, 7 * DAY)));
        e.grant["rel"] = json!("guest");
        assert_eq!(due(&e, now), None);
    }

    #[test]
    fn grants_that_could_not_be_sent_do_not_count() {
        let lab = Lab::new(&ALL, None);
        let fail = |now| {
            hand_over(&lab.path, &lab.root, lab.leaf.did(), now, |_| {
                bail!("the session ended")
            })
        };
        // Every renewal fails: nothing moves the end of the last grant.
        for half_day in 1..28 {
            let _ = fail(START + half_day * DAY / 2);
        }
        let exp = START + 14 * DAY;
        assert!(fail(exp + DAY).is_err(), "chat was due");
        assert!(lab.connect(exp + 31 * DAY).is_empty());
        assert_eq!(uses(&lab.connect(exp + 29 * DAY)), ["chat", "profile"]);
    }

    #[test]
    fn a_failed_send_is_repeated_from_the_last_grant() {
        let lab = Lab::new(&[Purpose::Ai, Purpose::Tunnel], None);
        let now = START + DAY * 3 / 4;
        assert!(hand_over(&lab.path, &lab.root, lab.leaf.did(), now, |_| bail!("gone")).is_err());
        // Its replacement would still be valid here; the last grant is not.
        assert!(lab.connect(START + DAY).is_empty());
        assert_eq!(uses(&lab.connect(START + 6 * DAY)), ["ai"]);
        assert!(lab.connect(START + 6 * DAY + 1).is_empty(), "sent once");
    }

    #[test]
    fn a_device_back_in_time_gets_its_renewals() {
        let lab = Lab::new(&ALL, None);
        assert_eq!(uses(&lab.connect(START + DAY * 3 / 4)), ["tunnel"]);
        let got = lab.connect(START + 6 * DAY);
        assert_eq!(uses(&got), ["ai", "escrow"], "the tunnel grant had expired");
        // Off for a week right before the chat grant would be renewed.
        // The escrow grant of day 6 has run out by then and comes back.
        let got = lab.connect(START + 14 * DAY - 1);
        assert_eq!(uses(&got), ["chat", "profile", "escrow"]);
        assert_eq!(got[0].1, START + 28 * DAY - 1);
    }

    #[test]
    fn a_chosen_or_unknown_lifetime_is_neither_extended_nor_restored() {
        let lab = Lab::new(&[Purpose::Chat], Some(Duration::days(2)));
        let got = lab.connect(START + DAY + 1);
        assert_eq!(got, [("chat".to_string(), START + 3 * DAY + 1)]);
        assert!(lab.connect(START + 4 * DAY).is_empty());
        let lab = Lab::new(&[Purpose::Escrow], Some(Duration::days(7)));
        assert!(lab.connect(START + 8 * DAY).is_empty());

        // Records of earlier versions do not say who chose the lifetime.
        let mut old = serde_json::to_value(entry(Purpose::Chat, 7 * DAY)).unwrap();
        old.as_object_mut().unwrap().remove("lifetime_chosen");
        old.as_object_mut().unwrap().remove("restored_at");
        let old: Entry = serde_json::from_value(old).unwrap();
        assert_eq!(due(&old, START + 4 * DAY), Some((Reissue::Renew, 7 * DAY)));
        assert_eq!(due(&old, START + 8 * DAY), None);
    }

    #[test]
    fn a_revoked_or_foreign_device_gets_nothing() {
        for now in [START + 10 * DAY, START + 20 * DAY] {
            let lab = Lab::new(&BROWSER_DEFAULT, None);
            let other = crate::identity::for_test();
            assert!(lab.connect_as(other.did(), now).is_empty());
            crate::auth_state::revoke_device(&lab.root, lab.leaf.did(), 1).unwrap();
            assert!(lab.connect(now).is_empty());

            let lab = Lab::new(&[Purpose::Chat], None);
            let id = load_from(&lab.path).unwrap()[0]
                .view()
                .unwrap()
                .id
                .to_string();
            crate::auth_state::revoke_grants(&lab.root, &[id]).unwrap();
            assert!(lab.connect(now).is_empty());

            // Not listed in the state record.
            let lab = Lab::new(&[Purpose::Chat], None);
            let stray = crate::identity::for_test();
            let grant = issue(&lab.root, stray.did(), Purpose::Chat, 14 * DAY, START).unwrap();
            record_in(&lab.path, vec![entry_of(&grant, false)], START).unwrap();
            assert!(lab.connect_as(stray.did(), now).is_empty());
        }
    }

    #[test]
    fn reconnecting_quickly_does_not_issue_more_and_more() {
        let lab = Lab::new(&BROWSER_DEFAULT, None);
        let attempts = Mutex::default();
        let now = START + 20 * DAY;
        let issued = std::cell::Cell::new(0);
        let connect = |now, works: bool| {
            renew(&lab.path, &lab.root, lab.leaf.did(), now, &attempts, |g| {
                issued.set(issued.get() + g.len());
                if works { Ok(()) } else { bail!("gone") }
            })
        };
        for i in 0..50 {
            let _ = connect(now + i, false);
        }
        assert_eq!(issued.get(), 3 * MAX_ATTEMPTS);
        assert!(load_from(&lab.path).unwrap().len() <= 4 + 3, "no pile-up");
        assert_eq!(connect(now + ATTEMPT_WINDOW_MS + 50, true).unwrap(), 3);
        for i in 51..100 {
            assert_eq!(connect(now + ATTEMPT_WINDOW_MS + i, true).unwrap(), 0);
        }
        assert_eq!(issued.get(), 3 * MAX_ATTEMPTS + 3);
    }

    #[test]
    fn a_new_grant_replaces_the_expired_one() {
        let lab = Lab::new(&[Purpose::Chat], None);
        let now = START + 20 * DAY;
        let grant = issue(&lab.root, lab.leaf.did(), Purpose::Chat, DAY, now).unwrap();
        record_in(&lab.path, vec![entry_of(&grant, true)], now).unwrap();
        assert!(lab.connect(now + 1).is_empty());
        assert!(
            lab.connect(now + 2 * DAY).is_empty(),
            "the user chose one day"
        );
    }

    #[test]
    fn lifetimes_respect_the_cap_of_each_use() {
        let tunnel = lifetime_ms(Purpose::Tunnel, Some(Duration::days(2))).unwrap_err();
        assert!(tunnel.to_string().contains("24 hours"));
        assert!(lifetime_ms(Purpose::Chat, Some(Duration::days(15))).is_err());
        assert_eq!(lifetime_ms(Purpose::Chat, None).unwrap(), 14 * DAY);
        assert_eq!(lifetime_ms(Purpose::Profile, None).unwrap(), 14 * DAY);
        assert_eq!(lifetime_ms(Purpose::Ai, None).unwrap(), 7 * DAY);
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

    /// A record as v0.4.0-beta.4 writes it, with made-up values.
    fn published_v1() -> Value {
        let grant = json!({
            "id": "dummy", "iss": "did:key:dummy-root", "aud": "did:key:dummy-leaf",
            "use": "chat", "nbf": START, "exp": START + DAY,
        });
        json!({"v": 1, "grants": [
            {"grant": grant, "renewable": true, "delivered": true, "revoked_at": null,
             "lifetime_chosen": false, "restored_at": null},
            {"grant": grant, "renewable": false, "delivered": false, "revoked_at": START,
             "lifetime_chosen": true, "restored_at": START, "first": true},
        ]})
    }

    /// The error for `content`, which must also stop writes and stay as it is.
    fn refusal(content: &Value) -> String {
        let path = std::env::temp_dir().join(format!("mistl-grants-{}.json", random_id()));
        let bytes = serde_json::to_vec(content).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let error = load_from(&path).unwrap_err();
        assert!(record_in(&path, vec![entry(Purpose::Chat, DAY)], START).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        std::fs::remove_file(&path).unwrap();
        format!("{error:#}")
    }

    /// If this fails, the form changed: add a version instead of editing v1.
    #[test]
    fn the_published_v1_is_read_and_written_unchanged() {
        let path = std::env::temp_dir().join(format!("mistl-grants-{}.json", random_id()));
        let published = published_v1();
        std::fs::write(&path, serde_json::to_vec(&published).unwrap()).unwrap();
        let grants = load_from(&path).unwrap();
        assert!(!grants[0].first && grants[1].first);
        save_to(&path, grants).unwrap();
        let written: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(written, published);
    }

    #[test]
    fn an_unknown_version_is_named_even_if_its_fields_are_unknown() {
        for v in [0, 2, 256, 257] {
            let mut file = published_v1();
            file["v"] = json!(v);
            let named = format!("has version {v}, but this mistl only reads version 1");
            assert!(refusal(&file).contains(&named));

            file["added"] = json!(true);
            file["grants"][0]["added"] = json!({"any": "form"});
            assert!(refusal(&file).contains(&named));

            file["grants"] = json!("another form");
            assert!(refusal(&file).contains(&named));
        }
    }

    #[test]
    fn v1_with_another_form_or_no_version_is_damaged() {
        let mut added = published_v1();
        added["grants"][0]["added"] = json!(true);
        let mut unreadable = published_v1();
        unreadable["grants"][0]["grant"]["exp"] = json!("soon");
        let mut unversioned = published_v1();
        unversioned.as_object_mut().unwrap().remove("v");
        let mut text = published_v1();
        text["v"] = json!("1");
        for file in [added, unreadable, unversioned, text] {
            let error = refusal(&file);
            assert!(error.contains("grants.json is damaged"), "{error}");
        }
    }

    #[test]
    fn vault_codes_need_a_live_escrow_grant_of_a_listed_device() {
        let now = START + DAY;
        let holds = |lab: &Lab, root: &Identity, leaf: &str, now| {
            vault_grant_in(&load_from(&lab.path).unwrap(), root.did(), leaf, now)
        };
        let lab = Lab::new(&BROWSER_DEFAULT, None);
        let other = crate::identity::for_test();
        assert!(holds(&lab, &lab.root, lab.leaf.did(), now));
        assert!(!holds(&lab, &other, lab.leaf.did(), now));
        assert!(!holds(&lab, &lab.root, other.did(), now));
        // Expired, until the new grant was handed over.
        let back = START + 10 * DAY;
        assert!(!holds(&lab, &lab.root, lab.leaf.did(), back));
        let lost = hand_over(&lab.path, &lab.root, lab.leaf.did(), back, |_| {
            bail!("gone")
        });
        assert!(lost.is_err());
        assert!(!holds(&lab, &lab.root, lab.leaf.did(), back));
        assert!(uses(&lab.connect(back)).contains(&"escrow"));
        assert!(holds(&lab, &lab.root, lab.leaf.did(), back));
        crate::auth_state::revoke_device(&lab.root, lab.leaf.did(), 1).unwrap();
        assert!(!holds(&lab, &lab.root, lab.leaf.did(), back));

        let lab = Lab::new(&[Purpose::Chat, Purpose::Ai], None);
        assert!(!holds(&lab, &lab.root, lab.leaf.did(), now));

        let entries = |change: &dyn Fn(&mut Entry)| {
            let lab = Lab::new(&[Purpose::Escrow], None);
            let mut entries = load_from(&lab.path).unwrap();
            change(&mut entries[0]);
            vault_grant_in(&entries, lab.root.did(), lab.leaf.did(), now)
        };
        assert!(entries(&|_| {}));
        assert!(!entries(&|e| e.grant["rel"] = json!("guest")));
        assert!(!entries(&|e| e.grant["act"] = json!(["read"])));
        assert!(!entries(&|e| e.grant["res"] = json!("room/slot")));
        assert!(!entries(&|e| e.grant["to"] = json!(["did:key:z"])));
        assert!(!entries(&|e| e.grant["lim"] = json!({})));
        assert!(!entries(&|e| e.delivered = false));
        assert!(!entries(&|e| e.revoked_at = Some(1)));
    }

    fn reopened(lab: &Lab, got: &mut Vec<Value>, now: i64) -> bool {
        reopen_in(&lab.path, &lab.root, lab.leaf.did(), now, |documents| {
            got.extend(documents.iter().map(|d| serde_json::from_str(d).unwrap()));
            Ok(())
        })
        .unwrap()
    }

    #[test]
    fn an_expired_tunnel_grant_reopens_for_30_days() {
        let exp = START + DAY;
        for (now, allowed) in [
            (exp - 1, false),
            (exp + 5 * DAY, true),
            (exp + 30 * DAY, true),
            (exp + 31 * DAY, false),
        ] {
            let lab = Lab::new(&[Purpose::Tunnel], None);
            let mut got = Vec::new();
            assert_eq!(reopened(&lab, &mut got, now), allowed, "{now}");
            assert_eq!(got.len(), usize::from(allowed));
            if allowed {
                assert_eq!(got[0]["exp"], now + DAY);
                assert!(!reopened(&lab, &mut got, now), "not expired any more");
                let rows = rows(&load_from(&lab.path).unwrap(), now);
                assert!(rows.iter().any(|r| r["restored_at"] == now));
            }
        }
    }

    #[test]
    fn reopening_keeps_a_narrow_scope_and_a_short_lifetime() {
        let lab = Lab::new(&[Purpose::Chat], None);
        let grant = grant::issue(
            IssueParams {
                id: &random_id(),
                issuer: lab.root.did(),
                audience: lab.leaf.did(),
                relationship: Relationship::Device,
                purpose: Purpose::Tunnel,
                actions: &["connect"],
                resource: "*",
                nbf: START,
                exp: START + 3_600_000,
                parent: None,
                verifiers: None,
                limit: None,
            },
            |message| lab.root.sign(message),
        )
        .unwrap();
        record_in(&lab.path, vec![entry_of(&grant, true)], START).unwrap();
        let mut got = Vec::new();
        assert!(reopened(&lab, &mut got, START + DAY));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0]["use"], "tunnel");
        assert_eq!(got[0]["act"], json!(["connect"]));
        assert_eq!(got[0]["exp"], START + DAY + 3_600_000);
    }

    #[test]
    fn reopening_is_refused_to_others_and_after_revocation() {
        let now = START + 6 * DAY;
        let try_reopen = |lab: &Lab, root: &Identity, leaf: &str| {
            reopen_in(&lab.path, root, leaf, now, |_| panic!("must not be sent")).unwrap()
        };

        // Other uses only.
        let lab = Lab::new(&[Purpose::Chat, Purpose::Ai], None);
        assert!(!try_reopen(&lab, &lab.root, lab.leaf.did()));

        let lab = Lab::new(&[Purpose::Tunnel], None);
        let other = crate::identity::for_test();
        assert!(!try_reopen(&lab, &lab.root, other.did()));
        // Not the identity that issued it.
        assert!(!try_reopen(&lab, &other, lab.leaf.did()));
        let scope = scope_in(&lab.path, lab.root.did(), lab.leaf.did(), now).unwrap();
        assert!(scope.is_some());
        // Revoked between request and approval.
        crate::auth_state::revoke_device(&lab.root, lab.leaf.did(), 1).unwrap();
        assert!(!try_reopen(&lab, &lab.root, lab.leaf.did()));

        let lab = Lab::new(&[Purpose::Tunnel], None);
        let entries = load_from(&lab.path).unwrap();
        let id = entries[0].view().unwrap().id.to_string();
        crate::auth_state::revoke_grants(&lab.root, &[id]).unwrap();
        assert!(!try_reopen(&lab, &lab.root, lab.leaf.did()));
    }
}
