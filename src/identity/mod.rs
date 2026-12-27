//! Identity: user profile + `did:key` Ed25519 key management.
//!
//! Interop contract (matches tc-storage `src/crypto/didIdentity.ts`):
//! - DID = `did:key:z<base58btc(0xed01 multicodec prefix + raw ed25519 pubkey)>`
//! - Private key persisted as PKCS8 in `<data_dir>/identity/` (see [`store`])
//!
//! Other modules depend on the exact signatures of [`Identity`] and
//! [`current`]; do not change them without updating callers.

mod backup;
pub(crate) mod delegation;
pub(crate) mod grants;
pub(crate) mod join;
mod pairing;
mod protect;
pub(crate) mod reopen;
pub(crate) mod revocation;
mod seal;
pub(crate) mod sidecar;
mod store;
mod succession;

pub use delegation::{ResolvedSender, resolve_verified_sender};

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;

use crate::config;
use crate::daemon::AppState;

/// Multicodec prefix for an Ed25519 public key (`0xed 0x01`), per the
/// did:key spec and tc-storage's `ed25519PublicKeyMulticodec`.
const MULTICODEC_ED25519_PUB: [u8; 2] = [0xed, 0x01];

/// Length of every Ed25519 `did:key` string: `did:key:` (8) + `z` (1) +
/// base58btc of the 34-byte `0xed01 || pubkey` (always 47 characters, since
/// the `0xed01` prefix pins the value's magnitude).
pub(crate) const ED25519_DID_KEY_LEN: usize = 56;

/// Lazily-loaded singleton identity for this daemon process.
static IDENTITY: OnceCell<Arc<Identity>> = OnceCell::const_new();

/// The local user's DID identity (Ed25519 keypair + profile).
pub struct Identity {
    did: String,
    signing_key: SigningKey,
    created_at: String,
}

impl Identity {
    /// The `did:key:z6Mk...` string for this identity.
    pub fn did(&self) -> &str {
        &self.did
    }

    /// Stable node id used with mistlib (derived from the DID): the first 16
    /// hex characters of `sha256(did)`. This exact derivation is a
    /// cross-module contract shared with the daemon's p2p modules.
    pub fn node_id(&self) -> String {
        node_id_for_did(&self.did)
    }

    /// Sign arbitrary bytes with the Ed25519 key, returning the raw 64-byte
    /// signature.
    pub fn sign(&self, data: &[u8]) -> Vec<u8> {
        self.signing_key.sign(data).to_bytes().to_vec()
    }

    /// The Ed25519 public key backing this identity.
    #[allow(dead_code)]
    pub fn verifying_key(&self) -> VerifyingKey {
        self.signing_key.verifying_key()
    }

    /// RFC 3339 timestamp recorded when this identity was first generated.
    pub fn created_at(&self) -> &str {
        &self.created_at
    }
}

/// Derive the mistlib node id from a DID: first 16 hex chars of `sha256(did)`.
///
/// To check that a sender's id belongs to its DID use [`did_has_node_id`]:
/// peers may also use a key-bound id.
pub fn node_id_for_did(did: &str) -> String {
    let digest = Sha256::digest(did.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// Domain separation for [`key_bound_node_id`].
const KEY_BOUND_NODE_ID_CONTEXT: &[u8] = b"mistlib/node-id/v1\0";

/// The 128-bit node id bound to an Ed25519 public key: `k1` and the first 16
/// bytes of `sha256("mistlib/node-id/v1" || 0x00 || raw key)` in lowercase
/// hex. Peers may use it; this node's own id is still [`node_id_for_did`].
fn key_bound_node_id(pubkey: &[u8; 32]) -> String {
    let digest = Sha256::new()
        .chain_update(KEY_BOUND_NODE_ID_CONTEXT)
        .chain_update(pubkey)
        .finalize();
    format!("k1{}", hex::encode(&digest[..16]))
}

fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether `node` has the form of a key-bound id: `k1` + 32 lowercase hex.
pub fn is_key_bound_node_id(node: &str) -> bool {
    node.strip_prefix("k1")
        .is_some_and(|hash| is_lower_hex(hash, 32))
}

/// Whether `node` has the form of a node id, 64-bit or key-bound.
pub fn is_node_id(node: &str) -> bool {
    is_lower_hex(node, 16) || is_key_bound_node_id(node)
}

/// Whether `node` is a node id of `did`. This is the only check that ties the
/// two together: a key-bound id is compared with the key alone and never falls
/// back to the 64-bit id; anything else is compared with [`node_id_for_did`].
///
/// A rule that names a node id is matched with this too, so it holds for an
/// authenticated DID no matter which of its ids the peer currently uses.
pub fn did_has_node_id(did: &str, node: &str) -> bool {
    if is_key_bound_node_id(node) {
        pubkey_from_did(did).is_ok_and(|key| key_bound_node_id(&key) == node)
    } else {
        node_id_for_did(did) == node
    }
}

/// The key-bound node id of a test identity.
#[cfg(test)]
pub(crate) fn key_bound_node_id_for_did(did: &str) -> String {
    key_bound_node_id(&pubkey_from_did(did).unwrap())
}

/// Node ids close to those of `did` that must not pass for it.
#[cfg(test)]
pub(crate) fn wrong_node_ids_for_did(did: &str) -> Vec<String> {
    let id = key_bound_node_id_for_did(did);
    let did_hash = hex::encode(&Sha256::digest(did.as_bytes())[..16]);
    vec![
        key_bound_node_id_for_did(for_test().did()),
        format!("k1{did_hash}"),
        id.to_uppercase(),
        format!("k1{}", id[2..].to_uppercase()),
        format!("K1{}", &id[2..]),
        id[..33].to_owned(),
        format!("{id}0"),
        id[2..].to_owned(),
        format!("k1{}", node_id_for_did(did)),
        format!("k2{}", &id[2..]),
    ]
}

/// A signed message of `identity`, as sent by a peer that uses `node` as its
/// id: every mention of the 64-bit id is replaced before signing again.
#[cfg(test)]
pub(crate) fn resign_as(bytes: &[u8], identity: &Identity, node: &str) -> Vec<u8> {
    let text = std::str::from_utf8(bytes).unwrap();
    let text = text.replace(&identity.node_id(), node);
    let mut wire: Value = serde_json::from_str(&text).unwrap();
    crate::wiresign::sign_wire(&mut wire, identity).unwrap();
    serde_json::to_vec(&wire).unwrap()
}

/// Verify an Ed25519 signature against a `did:key` DID.
pub fn verify(did: &str, data: &[u8], signature: &[u8]) -> Result<bool> {
    let pubkey_bytes = pubkey_from_did(did)?;
    let verifying_key = VerifyingKey::from_bytes(&pubkey_bytes)
        .map_err(|e| anyhow!("invalid ed25519 public key: {e}"))?;
    let signature =
        Signature::try_from(signature).map_err(|e| anyhow!("invalid signature: {e}"))?;
    Ok(verifying_key.verify(data, &signature).is_ok())
}

/// Extract the raw 32-byte Ed25519 public key from a `did:key:z...` string.
///
/// `pub(crate)` (rather than private) so [`delegation`] and [`pairing`] can
/// reuse it to validate a delegation's `leaf`/`root` without re-implementing
/// did:key decoding -- there must be exactly one did:key implementation in
/// this crate. Keys that would make a signature ambiguous are rejected (see
/// [`is_ambiguous_pubkey`]).
pub(crate) fn pubkey_from_did(did: &str) -> Result<[u8; 32]> {
    // Untrusted peer input reaches this (wiresign::verify_wire on mistlib's
    // dispatch thread) and bs58 decoding is quadratic in the input length,
    // so reject anything that can't be an Ed25519 did:key before decoding.
    if did.len() != ED25519_DID_KEY_LEN {
        bail!("DID is not an Ed25519 did:key (unexpected length)");
    }
    let multibase = did.strip_prefix("did:key:").context("not a did:key DID")?;
    let encoded = multibase
        .strip_prefix('z')
        .context("expected base58btc multibase ('z' prefix)")?;
    let bytes = bs58::decode(encoded)
        .into_vec()
        .map_err(|e| anyhow!("invalid base58btc encoding: {e}"))?;
    if bytes.len() != 34
        || bytes[0] != MULTICODEC_ED25519_PUB[0]
        || bytes[1] != MULTICODEC_ED25519_PUB[1]
    {
        bail!("DID key is not an Ed25519 public key");
    }
    let mut pubkey = [0u8; 32];
    pubkey.copy_from_slice(&bytes[2..]);
    if is_ambiguous_pubkey(&pubkey) {
        bail!("DID key is a small-order or non-canonical Ed25519 public key");
    }
    Ok(pubkey)
}

/// Whether one signature could hold for many messages (small-order point) or
/// one point could have several DIDs (y >= p = 2^255 - 19). Generated keys are
/// never affected. Values off the curve are not reported: no signature
/// verifies with them.
fn is_ambiguous_pubkey(pubkey: &[u8; 32]) -> bool {
    let non_canonical_y =
        pubkey[0] >= 0xed && pubkey[1..31] == [0xff; 30] && pubkey[31] & 0x7f == 0x7f;
    non_canonical_y || VerifyingKey::from_bytes(pubkey).is_ok_and(|key| key.is_weak())
}

/// Build a `did:key:z...` string from a raw 32-byte Ed25519 public key.
fn did_from_pubkey(pubkey: &[u8; 32]) -> String {
    let mut bytes = Vec::with_capacity(34);
    bytes.extend_from_slice(&MULTICODEC_ED25519_PUB);
    bytes.extend_from_slice(pubkey);
    format!("did:key:z{}", bs58::encode(bytes).into_string())
}

/// Whether a file, named relative to `identity/`, belongs to the root key or
/// the secrets kept with it, in any form. Their metadata counts too: next to
/// another key it would point recovery at the wrong identity.
pub(crate) fn is_key_file(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == store::META || protect::may_hold_key(name))
}

/// Whether earlier releases cannot read the root key in `<data>/identity`.
pub(crate) fn key_is_protected(data: &Path) -> Result<bool> {
    store::is_protected(&data.join("identity"))
}

fn identity_dir() -> Result<PathBuf> {
    let dir = config::data_dir()?.join("identity");
    crate::statefile::create_private_dir(&dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

fn profile_path() -> Result<PathBuf> {
    Ok(identity_dir()?.join("profile.json"))
}

/// Load the identity from disk, if one has already been generated.
fn load_identity() -> Result<Option<Identity>> {
    let dir = identity_dir()?;
    for name in [store::RECORD, store::KEY] {
        crate::statefile::restrict_existing(&dir.join(name));
    }
    store::load_identity_in(&dir)
}

/// The DID stored on this machine, read without the daemon and without
/// creating or repairing any file. `None` when there is none yet or it
/// cannot be read. For offline commands (`mistl sign`) that only compare it.
pub(crate) fn stored_did() -> Option<String> {
    let dir = config::data_dir().ok()?.join("identity");
    match store::inspect(&dir).ok()? {
        store::State::Found(stored, _) => Some(stored.identity.did().to_string()),
        // Without the key: this runs often, and must not wait for a key store.
        store::State::Sealed(record) => Some(record.did().to_string()),
        _ => None,
    }
}

/// Generate a brand-new identity and persist it, seeding the profile with the
/// configured display name (if any) on first run. The caller holds
/// [`store::lock`] and has established that no identity is stored.
fn generate_identity_in(dir: &Path, display_name: Option<String>) -> Result<Identity> {
    let signing_key = SigningKey::generate(&mut OsRng);
    let identity = Identity {
        did: did_from_pubkey(&signing_key.verifying_key().to_bytes()),
        signing_key,
        created_at: Utc::now().to_rfc3339(),
    };

    // Seeded before the identity is committed: stopping in between leaves a
    // profile that the next start keeps, never an identity without one.
    let profile_path = dir.join("profile.json");
    if !profile_path.exists() {
        let profile = Profile {
            display_name,
            updated_at: Some(identity.created_at.clone()),
            ..Profile::default()
        };
        save_profile_to(&profile_path, &profile)?;
    }

    store::commit(dir, &identity, None)?;
    Ok(identity)
}

/// Load the stored identity, or generate one only if none was ever stored.
fn load_or_create_in(dir: &Path, display_name: Option<String>) -> Result<Identity> {
    let _guard = store::lock();
    match store::load_locked(dir)? {
        Some(identity) => Ok(identity),
        None => generate_identity_in(dir, display_name),
    }
}

async fn load_or_create(state: &AppState) -> Result<Arc<Identity>> {
    let dir = identity_dir()?;
    for name in [store::RECORD, store::KEY] {
        crate::statefile::restrict_existing(&dir.join(name));
    }
    let display_name = state.config().identity.display_name.clone();
    // A key store may take seconds to answer.
    let identity = tokio::task::spawn_blocking(move || load_or_create_in(&dir, display_name))
        .await
        .context("identity task")??;
    Ok(Arc::new(identity))
}

/// Get (lazily loading or generating on first call) the daemon's identity.
pub async fn current(state: &AppState) -> Result<Arc<Identity>> {
    let identity = IDENTITY.get_or_try_init(|| load_or_create(state)).await?;
    Ok(Arc::clone(identity))
}

/// User profile: a few well-known fields plus an open bag of extra string
/// fields (`profile.set` accepts any field name).
///
/// This is the interop document sibling apps (tc-chat, tc-storage) read: it
/// is persisted verbatim at `<data_dir>/identity/profile.json` and returned
/// (merged with `did`) by `profile.show`. See the "Profile document" section
/// in the README for the stable on-the-wire shape.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Profile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bio: Option<String>,
    /// Root CID (in the content store, `store.put`) of the profile image.
    /// Any ecosystem peer holding the block -- or able to resolve it over the
    /// shared CID-addressed store -- can fetch the avatar bytes by this CID,
    /// which keeps the profile portable without inlining image data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_cid: Option<String>,
    /// Small inline thumbnail for signed peer profile exchange.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_thumb: Option<String>,
    /// RFC 3339 timestamp of the last `profile.set`, so a peer that holds
    /// several observed copies of a profile can pick the freshest one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, String>,
}

impl Profile {
    /// Set (or, when `value` is empty, clear) a profile field. Known fields
    /// are typed; anything else is kept as a free-form string in `extra`.
    fn set_field(&mut self, field: &str, value: String) {
        let value = if value.is_empty() { None } else { Some(value) };
        match field {
            "display_name" => self.display_name = value,
            "bio" => self.bio = value,
            "avatar_cid" => self.avatar_cid = value,
            "avatar_thumb" => self.avatar_thumb = value,
            other => match value {
                Some(v) => {
                    self.extra.insert(other.to_string(), v);
                }
                None => {
                    self.extra.remove(other);
                }
            },
        }
    }
}

fn validate_profile_field(field: &str, value: &str) -> Result<()> {
    let cap = match field {
        "display_name" => Some(64),
        "bio" => Some(280),
        "avatar_cid" => Some(128),
        _ => None,
    };
    if cap.is_some_and(|cap| value.chars().count() > cap) {
        bail!("profile field `{field}` is too long");
    }
    if field == "avatar_thumb"
        && !value.is_empty()
        && !crate::net::peer_profile::valid_avatar(value)
    {
        bail!(
            "avatar_thumb must be a WebP, PNG or JPEG base64 data URL of at most 16384 characters"
        );
    }
    Ok(())
}

pub(crate) fn load_profile() -> Result<Profile> {
    let path = profile_path()?;
    if !path.exists() {
        return Ok(Profile::default());
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

fn save_profile(profile: &Profile) -> Result<()> {
    save_profile_to(&profile_path()?, profile)
}

fn save_profile_to(path: &Path, profile: &Profile) -> Result<()> {
    crate::statefile::write_private(path, serde_json::to_string_pretty(profile)?.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Merge a profile into `{ ...profile, did }`.
fn profile_with_did(profile: &Profile, did: &str) -> Result<Value> {
    let mut value = serde_json::to_value(profile)?;
    if let Value::Object(map) = &mut value {
        map.insert("did".to_string(), json!(did));
    }
    Ok(value)
}

fn parse_grant_ttl(args: &Value) -> Result<Option<chrono::Duration>> {
    args.get("ttl")
        .and_then(Value::as_str)
        .map(delegation::parse_short_duration)
        .transpose()
}

/// Handle `profile.*` and `key.*` IPC commands:
/// - `profile.show` `{}` -> profile JSON (`{did, display_name?, bio?,
///   avatar_cid?, avatar_thumb?, updated_at?, ...}`) -- the interop document read by peers
/// - `profile.set` `{field, value}` -> updated profile JSON; setting
///   `avatar_cid` points the profile at an image already in the content
///   store, and an empty `value` clears the field. Every set stamps
///   `updated_at`.
/// - `key.generate` `{}` -> `{did}` (errors if one already exists)
/// - `key.list` `{}` -> `[{did, created_at}]`
/// - `key.did` `{}` -> `{did}`
/// - `key.export` `{passphrase}` -> `{did, envelope}` (encrypted tc-storage identity)
/// - `key.import` `{data, passphrase?, force?, dry_run?}` ->
///   `{did, previous_did, changed, restart_required, backup_dir?}`; replacing
///   an existing identity requires `force` and backs up its key and metadata.
/// - `key.protection` `{}` -> `{did, protected, method, plain_files}`: how the
///   key is stored, without reading it.
/// - `key.protect` `{method?, confirm}` / `key.unprotect` `{confirm}` -> the same;
///   `key.protect` is refused while an update is pending or may be undone.
/// - `key.delegate` `{leaf, uses?, ttl?, kind?}` -> `{grants: [GrantV1]}`,
///   one `device` grant per use (default: the browser uses).
/// - `key.delegations` `{}` -> `[{id, use, aud, exp, expired, revoked_at, restored_at}]`
///   plus `{legacy: true, aud, exp, expired, revoked_at}` rows for
///   delegations of earlier versions, which are no longer accepted.
/// - `key.pair.start` `{uses?, ttl?, timeout?}` -> `{code, formatted_code,
///   room, expires_at}`; `uses` is what the browser may be granted.
///   `timeout` defaults to `"5m"`.
/// - `key.pair.status` `{}` -> `{status, code?, leaf?, app?, grants?,
///   expires_at?}`, `status` one of `none`/`waiting`/`issued`/`expired`/
///   `cancelled`.
/// - `key.pair.cancel` `{}` -> `{cancelled: bool}`
/// - `key.join.start` `{code, uses?, confirm?}` -> `{status: "waiting"}`, or
///   `{status: "confirm", devices, member_of}` when nothing was started.
/// - `key.join.status` / `key.join.cancel` / `key.leave`
pub async fn handle(cmd: &str, args: Value, state: &Arc<AppState>) -> Result<Value> {
    match cmd {
        "profile.show" => {
            let identity = current(state).await?;
            let profile = load_profile()?;
            profile_with_did(&profile, identity.did())
        }
        "profile.set" => {
            let field = args
                .get("field")
                .and_then(Value::as_str)
                .context("missing `field`")?;
            let value = args
                .get("value")
                .and_then(Value::as_str)
                .context("missing `value`")?;

            let identity = current(state).await?;
            let mut profile = load_profile()?;
            validate_profile_field(field, value)?;
            profile.set_field(field, value.to_string());
            profile.updated_at = Some(Utc::now().to_rfc3339());
            save_profile(&profile)?;
            crate::net::peer_profile::broadcast(&identity, &profile).await;
            profile_with_did(&profile, identity.did())
        }
        "key.generate" => {
            if load_identity()?.is_some() {
                bail!("a key already exists; refusing to overwrite it (see `mistl key did`)");
            }
            let identity = current(state).await?;
            Ok(json!({ "did": identity.did() }))
        }
        "key.list" => match load_identity()? {
            Some(identity) => Ok(json!([
                { "did": identity.did(), "created_at": identity.created_at() }
            ])),
            None => Ok(json!([])),
        },
        "key.did" => {
            let identity = current(state).await?;
            let mut response = json!({ "did": identity.did() });
            join::describe(&mut response);
            Ok(response)
        }
        "key.export" => {
            let passphrase = args
                .get("passphrase")
                .and_then(Value::as_str)
                .context("missing `passphrase`")?
                .to_string();
            backup::validate_export_passphrase(&passphrase)?;
            let identity = match load_identity()? {
                Some(identity) => Arc::new(identity),
                None => current(state).await?,
            };
            tokio::task::spawn_blocking(move || backup::export(&identity, &passphrase))
                .await
                .context("export task")?
        }
        "key.import" => {
            let identity = backup::decode_import(&args).await?;
            let dir = config::data_dir()?.join("identity");
            let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
            let dry_run = args
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            tokio::task::spawn_blocking(move || {
                backup::import_into(&dir, &identity, force, dry_run)
            })
            .await
            .context("import task")?
        }
        "key.protection" | "key.protect" | "key.unprotect" => {
            let (dir, cmd) = (identity_dir()?, cmd.to_owned());
            let uptime = state.started_at.elapsed();
            tokio::task::spawn_blocking(move || {
                let _no_update = (cmd == "key.protect")
                    .then(|| crate::update::hold_for_key_protection(uptime))
                    .transpose()?;
                protect::handle(&dir, &cmd, &args)
            })
            .await
            .context("protection task")?
        }
        "key.delegate" => {
            join::ensure_can_issue()?;
            let leaf = args
                .get("leaf")
                .and_then(Value::as_str)
                .context("missing `leaf`")?;
            let uses = grants::parse_uses(args.get("uses"))?;
            let ttl = parse_grant_ttl(&args)?;
            let kind = match args.get("kind").and_then(Value::as_str) {
                Some("native") => mist_auth::state::DeviceKind::Native,
                _ => mist_auth::state::DeviceKind::Browser,
            };

            let identity = current(state).await?;
            let now = Utc::now().timestamp_millis();
            let issued = grants::issue_all(&identity, leaf, &uses, ttl, now)?;
            grants::commit(&identity, leaf, &issued, ttl.is_some(), kind)?;
            let issued: Vec<&Value> = issued.iter().map(|g| g.as_json()).collect();
            Ok(json!({ "grants": issued }))
        }
        "key.revoke" => {
            let leaf = args
                .get("leaf")
                .and_then(Value::as_str)
                .context("missing `leaf`")?;
            let now = Utc::now();
            let at = match args.get("at").and_then(Value::as_str) {
                Some(at) => revocation::parse_at(at)?,
                None => now,
            };
            let reason = args.get("reason").and_then(Value::as_str);
            let identity = current(state).await?;
            // The latest document this daemon issued, then any the caller
            // brings (`--from`, e.g. issued on another machine).
            let mut previous: Vec<revocation::Document> = revocation::load_latest(identity.did())
                .context(
                    "nothing was revoked, because the new document would lose the earlier \
                     revocations; `mistl key revoke-device` still removes a device",
                )?
                .into_iter()
                .collect();
            for doc in args
                .get("from")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                previous.push(revocation::parse(doc).context("--from")?);
            }
            let doc = revocation::issue(&identity, leaf, at, reason, &previous, now)?;
            revocation::save_latest(&doc)?;
            crate::auth_state::revoke_device(&identity, leaf, at.timestamp_millis())?;
            grants::mark_revoked(leaf, at.timestamp_millis())?;
            Ok(doc)
        }
        "key.delegations" => {
            let now = Utc::now().timestamp_millis();
            let mut out = grants::rows(&grants::load()?, now);
            let revoked = stored_did()
                .and_then(|did| revocation::load_latest(&did).ok().flatten())
                .map(|doc| doc.entries)
                .unwrap_or_default();
            // Delegations of earlier versions: listed so the user can see
            // which devices need a new grant.
            for d in delegation::load_delegations()? {
                let exp = chrono::DateTime::parse_from_rfc3339(&d.exp)
                    .map(|exp| exp.timestamp_millis())
                    .unwrap_or(0);
                let revoked_at = revoked
                    .iter()
                    .find(|e| e.leaf == d.leaf)
                    .map(|e| revocation::format_time(e.revoked_at));
                out.push(json!({
                    "legacy": true, "aud": d.leaf, "exp": exp,
                    "expired": exp <= now, "revoked_at": revoked_at,
                }));
            }
            Ok(json!(out))
        }
        "key.pair.start" => {
            let ttl = parse_grant_ttl(&args)?;
            let uses = grants::parse_uses(args.get("uses"))?;
            // Refuse a ttl over an allowed use's cap before showing a code.
            for &purpose in &uses {
                grants::lifetime_ms(purpose, ttl)?;
            }
            let timeout_str = args.get("timeout").and_then(Value::as_str).unwrap_or("5m");
            let timeout = delegation::parse_short_duration(timeout_str)?;

            let (code, room, expires_at) =
                pairing::start_pairing(state, uses, ttl, timeout).await?;
            Ok(json!({
                "code": code,
                "formatted_code": pairing::format_code(&code),
                "room": room,
                "expires_at": expires_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            }))
        }
        "key.pair.status" => Ok(pairing::status_json()),
        "key.pair.cancel" => Ok(json!({ "cancelled": pairing::cancel().await })),
        "key.next.create"
        | "key.next.confirm"
        | "key.succeed"
        | "key.succeed.devices"
        | "key.succeed.restore" => succession::handle(cmd, args, state).await,
        "key.join.start" => join::start(state, &args).await,
        "key.join.status" => Ok(join::status_json()),
        "key.join.cancel" => Ok(json!({ "cancelled": join::cancel().await })),
        "key.leave" => join::leave().await,
        _ => bail!("unknown identity command: {cmd}"),
    }
}

/// Test-only constructor for callers *outside* this module (e.g.
/// `crate::wiresign`'s tests) that need a real [`Identity`] to exercise
/// `sign_wire`/`verify_wire` without touching this machine's real,
/// persistent per-user identity -- [`current`] writes to
/// `crate::config::data_dir()`, which would be an unacceptable side effect
/// from a test (see the recommendation left in `wiresign.rs`'s test module
/// doc, from Wave 1's file-ownership split). A fresh in-memory Ed25519
/// keypair every call; never persisted to disk.
#[cfg(test)]
pub(crate) fn for_test() -> Identity {
    let signing_key = SigningKey::generate(&mut OsRng);
    let did = did_from_pubkey(&signing_key.verifying_key().to_bytes());
    Identity {
        did,
        signing_key,
        created_at: Utc::now().to_rfc3339(),
    }
}

/// An in-memory identity from a fixed Ed25519 seed, for shared test vectors.
#[cfg(test)]
pub(crate) fn identity_from_seed(seed: [u8; 32]) -> Identity {
    let signing_key = SigningKey::from_bytes(&seed);
    let did = did_from_pubkey(&signing_key.verifying_key().to_bytes());
    Identity {
        did,
        signing_key,
        created_at: Utc::now().to_rfc3339(),
    }
}

/// A deterministic, well-formed Ed25519 `did:key` for tests, derived from
/// `[seed; 32]` so fixtures need no literal key strings.
#[cfg(test)]
pub(crate) fn did_for_seed(seed: u8) -> String {
    did_from_pubkey(
        &SigningKey::from_bytes(&[seed; 32])
            .verifying_key()
            .to_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avatar_thumb_validation_set_and_clear() {
        let mut p = Profile::default();
        for mime in ["webp", "png", "jpeg"] {
            let value = format!("data:image/{mime};base64,YWJj");
            validate_profile_field("avatar_thumb", &value).unwrap();
            p.set_field("avatar_thumb", value.clone());
            assert_eq!(p.avatar_thumb.as_deref(), Some(value.as_str()));
            assert!(!p.extra.contains_key("avatar_thumb"));
            assert_eq!(serde_json::to_value(&p).unwrap()["avatar_thumb"], value);
        }
        for bad in [
            "https://example.com/avatar.png",
            "data:image/svg+xml;base64,YWJj",
            "data:image/png;base64,",
            "data:image/png;base64,!!!!",
        ] {
            assert!(validate_profile_field("avatar_thumb", bad).is_err());
        }
        assert!(
            validate_profile_field(
                "avatar_thumb",
                &format!("data:image/png;base64,{}", "A".repeat(16384))
            )
            .is_err()
        );
        validate_profile_field("avatar_thumb", "").unwrap();
        p.set_field("avatar_thumb", String::new());
        assert!(p.avatar_thumb.is_none());
        assert!(
            serde_json::to_value(p)
                .unwrap()
                .get("avatar_thumb")
                .is_none()
        );
    }

    #[test]
    fn profile_exchange_field_caps() {
        for (field, cap) in [("display_name", 64), ("bio", 280), ("avatar_cid", 128)] {
            assert!(validate_profile_field(field, &"名".repeat(cap)).is_ok());
            assert!(validate_profile_field(field, &"名".repeat(cap + 1)).is_err());
        }
    }

    fn fresh_identity() -> Identity {
        let signing_key = SigningKey::generate(&mut OsRng);
        let did = did_from_pubkey(&signing_key.verifying_key().to_bytes());
        Identity {
            did,
            signing_key,
            created_at: Utc::now().to_rfc3339(),
        }
    }

    #[test]
    fn did_key_round_trip() {
        let signing_key = SigningKey::generate(&mut OsRng);
        let pubkey = signing_key.verifying_key().to_bytes();
        let did = did_from_pubkey(&pubkey);

        assert!(did.starts_with("did:key:z"));
        let decoded = pubkey_from_did(&did).expect("valid did:key");
        assert_eq!(decoded, pubkey);
    }

    #[test]
    fn did_key_uses_ed25519_multicodec_prefix() {
        let signing_key = SigningKey::generate(&mut OsRng);
        let pubkey = signing_key.verifying_key().to_bytes();
        let did = did_from_pubkey(&pubkey);
        let multibase = did.strip_prefix("did:key:z").unwrap();
        let raw = bs58::decode(multibase).into_vec().unwrap();
        assert_eq!(raw.len(), 34);
        assert_eq!(&raw[..2], &MULTICODEC_ED25519_PUB[..]);
        assert_eq!(&raw[2..], &pubkey[..]);
    }

    #[test]
    fn sign_and_verify_round_trip() {
        let identity = fresh_identity();
        let data = b"hello mistl";
        let signature = identity.sign(data);
        assert_eq!(signature.len(), 64);
        assert!(verify(identity.did(), data, &signature).unwrap());
    }

    #[test]
    fn verify_rejects_tampered_data_or_wrong_did() {
        let identity = fresh_identity();
        let other = fresh_identity();
        let data = b"hello mistl";
        let signature = identity.sign(data);

        assert!(!verify(identity.did(), b"goodbye mistl", &signature).unwrap());
        assert!(!verify(other.did(), data, &signature).unwrap());
    }

    #[test]
    fn verify_rejects_malformed_did() {
        let identity = fresh_identity();
        let signature = identity.sign(b"data");
        assert!(verify("did:key:znotbase58!!", b"data", &signature).is_err());
        assert!(verify("not-a-did", b"data", &signature).is_err());
    }

    /// Shared with mistsign (`test/didkey/weak-keys.json`).
    #[test]
    fn weak_and_non_canonical_did_keys_are_rejected() {
        let vectors: Value = serde_json::from_str(include_str!("fixtures/weak-keys.json")).unwrap();
        let cases = vectors["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 52);
        // R = identity, S = 0: holds for every message under the identity key.
        let mut constant = [0u8; 64];
        constant[0] = 1;
        for case in cases {
            let id = &case["id"];
            let did = case["input"]["did"].as_str().unwrap();
            let mut pubkey = [0u8; 32];
            hex::decode_to_slice(case["input"]["publicKeyHex"].as_str().unwrap(), &mut pubkey)
                .unwrap();
            assert_eq!(did_from_pubkey(&pubkey), did, "{id}");
            let valid = case["expected"]["valid"].as_bool().unwrap();
            assert_eq!(pubkey_from_did(did).is_ok(), valid, "{id}");
            for message in [b"one", b"two"] {
                assert!(!verify(did, message, &constant).unwrap_or(false), "{id}");
            }
        }
    }

    #[test]
    fn every_ed25519_did_key_has_the_fixed_length() {
        // The pre-decode length gate in `pubkey_from_did` relies on this.
        for _ in 0..256 {
            let identity = fresh_identity();
            assert_eq!(identity.did().len(), ED25519_DID_KEY_LEN);
            assert!(pubkey_from_did(identity.did()).is_ok());
        }
        // Boundary pubkeys (all-zero / all-0xff) pin both ends of the range.
        assert_eq!(did_from_pubkey(&[0u8; 32]).len(), ED25519_DID_KEY_LEN);
        assert_eq!(did_from_pubkey(&[0xffu8; 32]).len(), ED25519_DID_KEY_LEN);
    }

    #[test]
    fn pubkey_from_did_rejects_oversized_input_before_decoding() {
        // A huge base58 string would be quadratic to decode; it must be
        // rejected up front (and quickly) by the length gate.
        let huge = format!("did:key:z{}", "2".repeat(1_000_000));
        let started = std::time::Instant::now();
        assert!(pubkey_from_did(&huge).is_err());
        assert!(started.elapsed() < std::time::Duration::from_millis(100));
        let signature = fresh_identity().sign(b"data");
        assert!(verify(&huge, b"data", &signature).is_err());
    }

    #[test]
    fn node_id_is_first_16_hex_chars_of_sha256_of_did() {
        // A fixed vector, not a re-computation of the implementation: the
        // node id is how peers address this node across the tc-* apps, so
        // what matters is that a given DID keeps mapping to the same id, not
        // that the function agrees with a second copy of its own arithmetic
        // written out in the test.
        let did = "did:key:z6MkExampleDidForNodeIdTesting";
        assert_eq!(node_id_for_did(did), "d1a9220e96a8afd0");
    }

    #[test]
    fn profile_set_field_routes_known_and_extra_fields() {
        let mut profile = Profile::default();
        profile.set_field("display_name", "Ada".to_string());
        profile.set_field("bio", "Loves math".to_string());
        profile.set_field("avatar_cid", "bafyavatarcid".to_string());
        profile.set_field("custom_field", "custom value".to_string());

        assert_eq!(profile.display_name.as_deref(), Some("Ada"));
        assert_eq!(profile.bio.as_deref(), Some("Loves math"));
        assert_eq!(profile.avatar_cid.as_deref(), Some("bafyavatarcid"));
        assert_eq!(
            profile.extra.get("custom_field").map(String::as_str),
            Some("custom value")
        );

        let value = serde_json::to_value(&profile).unwrap();
        assert_eq!(value["display_name"], "Ada");
        assert_eq!(value["avatar_cid"], "bafyavatarcid");
        assert_eq!(value["custom_field"], "custom value");
    }

    #[test]
    fn profile_set_field_with_empty_value_clears_the_field() {
        let mut profile = Profile::default();
        profile.set_field("display_name", "Ada".to_string());
        profile.set_field("avatar_cid", "bafyavatarcid".to_string());
        profile.set_field("custom_field", "custom value".to_string());

        profile.set_field("display_name", String::new());
        profile.set_field("avatar_cid", String::new());
        profile.set_field("custom_field", String::new());

        assert_eq!(profile.display_name, None);
        assert_eq!(profile.avatar_cid, None);
        assert!(!profile.extra.contains_key("custom_field"));
    }

    #[test]
    fn key_bound_node_id_matches_the_shared_values() {
        let mut key = [0u8; 32];
        for (i, byte) in key.iter_mut().enumerate() {
            *byte = i as u8;
        }
        assert_eq!(
            key_bound_node_id(&key),
            "k190341b12c3cd96df257152606395ce69"
        );
        // From the protocol's auth-session vectors (dummy seeds).
        for (did, short, bound) in [
            (
                "did:key:z6Mkon3Necd6NkkyfoGoHxid2znGc59LU3K7mubaRcFbLfLX",
                "256caa6764a528a2",
                "k1e7e979985837d1caf784f6946dc79136",
            ),
            (
                "did:key:z6MkvRXNYcE7MMduynWTgeKbDaT1iijDSC8pZqXZc8rHPrf2",
                "6eb973e4adf21fb3",
                "k118e4571f9513f1af33b33331b68d7f2b",
            ),
        ] {
            assert!(did_has_node_id(did, short));
            assert!(did_has_node_id(did, bound));
            assert!(is_node_id(short) && is_node_id(bound));
            for wrong in [
                "k1be75aa028de3a1b71f5a40ad9de5fc70",
                "k1256caa6764a528a224a869c3a262233a",
                "k1E7E979985837D1CAF784F6946DC79136",
                "k1e7e979985837d1caf784f6946dc7913",
                "e7e979985837d1caf784f6946dc79136",
                "k1256caa6764a528a2",
                "",
                "k1",
            ] {
                assert!(!did_has_node_id(did, wrong), "{wrong}");
            }
            for wrong in wrong_node_ids_for_did(did) {
                assert!(!did_has_node_id(did, &wrong), "{wrong}");
            }
        }
    }

    #[test]
    fn a_did_without_a_key_has_no_key_bound_node_id() {
        let did = "did:key:z6MkExampleDidForNodeIdTesting";
        assert!(did_has_node_id(did, "d1a9220e96a8afd0"));
        assert!(!did_has_node_id(did, "k190341b12c3cd96df257152606395ce69"));
    }

    #[test]
    fn the_own_node_id_is_still_the_64_bit_one() {
        let identity = identity_from_seed([1; 32]);
        assert_eq!(identity.node_id(), node_id_for_did(identity.did()));
        assert_eq!(identity.node_id().len(), 16);
    }
}
