//! Crash-safe persistence of the identity key and its metadata.
//!
//! `identity.json` holds both, so a single atomic replacement commits them
//! together. `key.pkcs8.b64` + `meta.json` (the layout of earlier releases)
//! are written after that commit as a copy, so an older release still finds
//! the identity instead of generating a new one. The recovery rules are
//! described in `docs/identity.md`.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::pkcs8::{DecodePrivateKey, EncodePrivateKey};
use tracing::{info, warn};

use super::*;

pub(super) const RECORD: &str = "identity.json";
pub(super) const KEY: &str = "key.pkcs8.b64";
pub(super) const META: &str = "meta.json";

#[derive(Clone, Serialize, Deserialize)]
struct IdentityMeta {
    did: String,
    method: String,
    key_type: String,
    public_key_multibase: String,
    created_at: String,
    /// Set when the original creation time was lost and `created_at` is the
    /// time the metadata was rebuilt from the key.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    created_at_estimated: bool,
}

/// Contents of `identity.json`. No `Debug`: it carries the private key.
#[derive(Serialize, Deserialize)]
struct Record {
    #[serde(flatten)]
    meta: IdentityMeta,
    private_key_pkcs8: String,
}

/// Contents of a protected `identity.json`. Releases that do not know it find
/// no key, and refuse to start with a new one.
#[derive(Serialize, Deserialize)]
pub(super) struct SealedRecord {
    #[serde(flatten)]
    meta: IdentityMeta,
    pub(super) sealed_key: seal::Sealed,
}

impl SealedRecord {
    /// Not verified against the key.
    pub(super) fn did(&self) -> &str {
        &self.meta.did
    }

    pub(super) fn open_with(&self, unlocked: &seal::Unlocked) -> Result<Stored> {
        let key = unlocked.open(&self.sealed_key)?;
        parse_key(&key)
            .and_then(|key| matched(key, self.meta.clone()))
            .context("the protected key does not match its DID")
    }
}

/// Stands in for `key.pkcs8.b64` while the key is protected. Releases before
/// `identity.json` would generate a new identity if the file were missing.
pub(super) const PLACEHOLDER: &[u8] =
    b"# The key is protected in identity.json. Do not delete this file: see docs/identity.md\n";

pub(super) struct Stored {
    pub(super) identity: Identity,
    pub(super) created_at_estimated: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    /// A valid `identity.json`.
    Record,
    /// A matching `key.pkcs8.b64` + `meta.json` pair.
    Legacy,
    /// A copy saved under `backup/`.
    Backup,
    /// A surviving key whose metadata had to be rebuilt.
    Key,
}

pub(super) enum State {
    /// No identity has ever been stored here.
    Empty,
    Found(Stored, Source),
    /// `identity.json` holds a protected key. Nothing replaces it: another
    /// key found on the disk would be another person.
    Sealed(SealedRecord),
    /// Identity files exist but none yields a usable key.
    Unrecoverable,
}

/// Serializes every read-then-write of the identity files in this process.
pub(super) fn lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Load the identity, repairing or migrating the files on the way. `None`
/// means nothing was ever stored, so it is safe to generate a new identity.
pub(super) fn load_identity_in(dir: &Path) -> Result<Option<Identity>> {
    let _guard = lock();
    load_locked(dir)
}

/// [`load_identity_in`] for callers already holding [`lock`].
pub(super) fn load_locked(dir: &Path) -> Result<Option<Identity>> {
    match inspect(dir)? {
        State::Empty => Ok(None),
        State::Unrecoverable => Err(unrecoverable(dir, true)),
        State::Found(stored, source) => {
            // The identity in memory is good even if the disk cannot be
            // updated right now; the next load tries again.
            if let Err(error) = repair(dir, &stored, source) {
                warn!(error = %format!("{error:#}"), "could not update the identity files");
            }
            Ok(Some(stored.identity))
        }
        State::Sealed(record) => open_sealed(dir, &record).map(|stored| Some(stored.identity)),
    }
}

/// The protected identity. If its key store fails, only a plain copy of the
/// same key (left by an interrupted `key protect`) can stand in for it.
pub(super) fn open_sealed(dir: &Path, record: &SealedRecord) -> Result<Stored> {
    let protector = &record.sealed_key.protector;
    let error = match protector.unlock().and_then(|key| record.open_with(&key)) {
        Ok(stored) => return Ok(stored),
        Err(error) => error,
    };
    let key = read_optional(&dir.join(KEY))?;
    let meta = read_optional(&dir.join(META))?;
    if let Some(copy) = parse_pair(key.as_deref(), meta.as_deref())
        .filter(|copy| copy.identity.did() == record.did())
    {
        warn!(error = %format!("{error:#}"), "the protected key cannot be read; using its plain copy");
        return Ok(copy);
    }
    Err(anyhow!(
        "the key of {} is protected by {} and cannot be read: {error:#}. No new key was created. {}",
        record.did(),
        protector.method.name(),
        protector.hint()
    ))
}

/// Decide which identity the files describe, without writing anything. I/O
/// errors are returned rather than treated as damage, so that a passing read
/// failure never switches to an older identity.
pub(super) fn inspect(dir: &Path) -> Result<State> {
    let record = read_optional(&dir.join(RECORD))?;
    if let Some(stored) = record.as_deref().and_then(parse_record) {
        return Ok(State::Found(stored, Source::Record));
    }
    if let Some(sealed) = record.as_deref().and_then(parse_sealed) {
        return Ok(State::Sealed(sealed));
    }
    let key = read_optional(&dir.join(KEY))?;
    let meta = read_optional(&dir.join(META))?;
    if let Some(stored) = parse_pair(key.as_deref(), meta.as_deref()) {
        return Ok(State::Found(stored, Source::Legacy));
    }
    // The protected record is damaged or gone. The backups are other
    // identities, so do not turn to them.
    if key.as_deref() == Some(PLACEHOLDER) {
        return Ok(State::Unrecoverable);
    }

    let backups = read_backups(dir)?;
    let mut pairs: Vec<Stored> = backups
        .iter()
        .filter_map(|(key, meta)| parse_pair(key.as_deref(), meta.as_deref()))
        .collect();
    // A replacement that stopped between the two legacy files leaves
    // `meta.json` naming the previous identity: go back to its backup.
    let named_meta = meta
        .as_deref()
        .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok());
    if let Some(did) = named_meta.as_ref().and_then(|meta| meta["did"].as_str()) {
        if let Some(index) = pairs.iter().position(|p| p.identity.did() == did) {
            return Ok(State::Found(pairs.swap_remove(index), Source::Backup));
        }
        // The current metadata can still identify the previous key when its
        // backup copy of the metadata is missing or damaged.
        if let Some(signing_key) = backups
            .iter()
            .filter_map(|(key, _)| parse_key(key.as_deref()?))
            .find(|key| did_of(key) == did)
        {
            return Ok(State::Found(
                rebuild(signing_key, meta.as_deref()),
                Source::Backup,
            ));
        }
    }
    if let Some(key) = key.as_deref().and_then(parse_key) {
        return Ok(State::Found(rebuild(key, meta.as_deref()), Source::Key));
    }
    let record_key = record
        .as_deref()
        .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
        .and_then(|value| parse_key(value.get("private_key_pkcs8")?.as_str()?.as_bytes()));
    if let Some(key) = record_key {
        return Ok(State::Found(rebuild(key, record.as_deref()), Source::Key));
    }
    if let Some(stored) = pairs.into_iter().next() {
        return Ok(State::Found(stored, Source::Backup));
    }
    if let Some(stored) = backups
        .iter()
        .find_map(|(key, meta)| Some(rebuild(parse_key(key.as_deref()?)?, meta.as_deref())))
    {
        return Ok(State::Found(stored, Source::Backup));
    }

    let untouched = record.is_none()
        && key.is_none()
        && meta.is_none()
        && backups
            .iter()
            .all(|(key, meta)| key.is_none() && meta.is_none());
    Ok(if untouched {
        State::Empty
    } else {
        State::Unrecoverable
    })
}

/// Whether any current file is in the protected form, without opening it.
pub(super) fn is_protected(dir: &Path) -> Result<bool> {
    let record = read_optional(&dir.join(RECORD))?;
    Ok(record.as_deref().and_then(parse_sealed).is_some()
        || read_optional(&dir.join(KEY))?.as_deref() == Some(PLACEHOLDER))
}

/// Bring `identity.json` and the legacy copy in line with `stored`. Anything
/// about to be overwritten is saved under `preserved/` first, since it may be
/// the only copy of a key.
pub(super) fn repair(dir: &Path, stored: &Stored, source: Source) -> Result<()> {
    let record = read_optional(&dir.join(RECORD))?;
    let key = read_optional(&dir.join(KEY))?;
    let meta = read_optional(&dir.join(META))?;
    let record_ok = source == Source::Record;
    let copy_ok = parse_pair(key.as_deref(), meta.as_deref()).is_some_and(|copy| {
        copy.identity.did() == stored.identity.did()
            && copy.identity.created_at() == stored.identity.created_at()
            && copy.created_at_estimated == stored.created_at_estimated
    });
    if record_ok && copy_ok {
        return Ok(());
    }

    let did = stored.identity.did();
    if record_ok {
        warn!(%did, "legacy identity files differ from identity.json; rewriting them");
    } else if source == Source::Legacy && record.is_none() {
        info!(%did, "migrating the identity to identity.json");
    } else {
        let from = match source {
            Source::Record => "identity.json",
            Source::Legacy => "key.pkcs8.b64 and meta.json",
            Source::Backup => "a backup",
            Source::Key => "a key whose metadata was rebuilt",
        };
        warn!(%did, from, "identity files were incomplete or damaged; recovered");
    }

    if !record_ok && record.is_some() {
        preserve(dir, &[(RECORD, record.as_deref())])?;
    }
    if !copy_ok && (key.is_some() || meta.is_some()) {
        let saved = preserve(dir, &[(KEY, key.as_deref()), (META, meta.as_deref())])?;
        warn!(path = %saved.display(), "kept a copy of the replaced identity files");
    }
    if !record_ok {
        write_record(dir, &stored.identity, stored.created_at_estimated)?;
    }
    if !copy_ok {
        write_legacy(dir, &stored.identity, stored.created_at_estimated)?;
    }
    Ok(())
}

/// Make `identity` the stored identity. Replacing `identity.json` is the
/// commit point. A failure before replacement leaves the old identity in
/// place. If flushing the directory after replacement fails, durable
/// completion is uncertain. The next load repairs an incomplete legacy copy.
/// With `protect`, no plain copy of the key is written.
pub(super) fn commit(
    dir: &Path,
    identity: &Identity,
    protect: Option<&seal::Unlocked>,
) -> Result<()> {
    if let Some(unlocked) = protect {
        write_sealed(dir, identity, false, unlocked)?;
        return write_placeholder(dir, identity, false);
    }
    write_record(dir, identity, false)?;
    if let Err(error) = write_legacy(dir, identity, false) {
        warn!(error = %format!("{error:#}"), "identity saved, but its legacy copy was not updated");
    }
    Ok(())
}

/// The error for [`State::Unrecoverable`]. The damaged files stay where they
/// are, so later starts keep failing instead of generating a new identity.
pub(super) fn unrecoverable(dir: &Path, save_copy: bool) -> anyhow::Error {
    let mut message = format!(
        "the identity in {} is damaged and cannot be recovered; refusing to generate a new one",
        dir.display()
    );
    if save_copy {
        let saved = (|| -> Result<Option<PathBuf>> {
            let record = read_optional(&dir.join(RECORD))?;
            let key = read_optional(&dir.join(KEY))?;
            let meta = read_optional(&dir.join(META))?;
            if record.is_none() && key.is_none() && meta.is_none() {
                return Ok(None);
            }
            preserve(
                dir,
                &[
                    (RECORD, record.as_deref()),
                    (KEY, key.as_deref()),
                    (META, meta.as_deref()),
                ],
            )
            .map(Some)
        })();
        match saved {
            Ok(Some(path)) => message.push_str(&format!(" (copy saved in {})", path.display())),
            Ok(None) => {}
            Err(error) => message.push_str(&format!(" (saving a copy failed: {error:#})")),
        }
    }
    anyhow!(message)
}

pub(super) fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

pub(super) fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

type Pair = (Option<Vec<u8>>, Option<Vec<u8>>);

/// Key and metadata bytes of every `backup/<timestamp>/`, newest first.
fn read_backups(dir: &Path) -> Result<Vec<Pair>> {
    let root = dir.join("backup");
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", root.display())),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("reading {}", root.display()))?;
        let path = entry.path();
        let timestamped = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                chrono::NaiveDateTime::parse_from_str(name, "%Y%m%dT%H%M%SZ").is_ok()
            });
        if timestamped
            && entry
                .file_type()
                .with_context(|| format!("checking {}", path.display()))?
                .is_dir()
        {
            paths.push(path);
        }
    }
    paths.sort_by(|a, b| b.cmp(a));
    paths
        .iter()
        .map(|path| -> Result<Pair> {
            Ok((
                read_optional(&path.join(KEY))?,
                read_optional(&path.join(META))?,
            ))
        })
        .collect()
}

fn parse_key(bytes: &[u8]) -> Option<SigningKey> {
    let text = std::str::from_utf8(bytes).ok()?;
    let der = BASE64.decode(text.trim()).ok()?;
    SigningKey::from_pkcs8_der(&der).ok()
}

/// Whether `bytes` is `key.pkcs8.b64` of `identity`.
pub(super) fn is_copy_of(bytes: &[u8], identity: &Identity) -> bool {
    parse_key(bytes).is_some_and(|key| did_of(&key) == identity.did())
}

fn did_of(key: &SigningKey) -> String {
    did_from_pubkey(&key.verifying_key().to_bytes())
}

/// A key and metadata are usable only when they name the same DID.
fn matched(signing_key: SigningKey, meta: IdentityMeta) -> Option<Stored> {
    (meta.did == did_of(&signing_key)).then(|| Stored {
        identity: Identity {
            did: meta.did,
            signing_key,
            created_at: meta.created_at,
        },
        created_at_estimated: meta.created_at_estimated,
    })
}

fn parse_pair(key: Option<&[u8]>, meta: Option<&[u8]>) -> Option<Stored> {
    matched(parse_key(key?)?, serde_json::from_slice(meta?).ok()?)
}

fn parse_record(bytes: &[u8]) -> Option<Stored> {
    let record: Record = serde_json::from_slice(bytes).ok()?;
    matched(parse_key(record.private_key_pkcs8.as_bytes())?, record.meta)
}

pub(super) fn parse_sealed(bytes: &[u8]) -> Option<SealedRecord> {
    serde_json::from_slice(bytes).ok()
}

/// Rebuild the metadata of a surviving key. `did:key` follows from the key;
/// only the creation time can be lost.
fn rebuild(signing_key: SigningKey, damaged_meta: Option<&[u8]>) -> Stored {
    let did = did_of(&signing_key);
    let known = damaged_meta
        .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
        .filter(|value| value["did"].as_str() == Some(did.as_str()));
    let created_at = known
        .as_ref()
        .and_then(|value| value["created_at"].as_str())
        .map(str::to_string);
    let created_at_estimated = created_at.is_none()
        || known
            .as_ref()
            .is_some_and(|value| value["created_at_estimated"] == true);
    Stored {
        identity: Identity {
            did,
            signing_key,
            created_at: created_at.unwrap_or_else(|| Utc::now().to_rfc3339()),
        },
        created_at_estimated,
    }
}

fn encode_key(signing_key: &SigningKey) -> Result<String> {
    let der = signing_key.to_pkcs8_der().context("encoding PKCS8 key")?;
    Ok(BASE64.encode(der.as_bytes()))
}

fn meta_of(identity: &Identity, created_at_estimated: bool) -> IdentityMeta {
    let did = identity.did();
    IdentityMeta {
        did: did.to_string(),
        method: "did:key".into(),
        key_type: "Ed25519".into(),
        public_key_multibase: did.strip_prefix("did:key:").unwrap_or(did).to_string(),
        created_at: identity.created_at().to_string(),
        created_at_estimated,
    }
}

pub(super) fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    crate::statefile::write_private(path, bytes)
        .with_context(|| format!("writing {}", path.display()))
}

pub(super) fn write_record(
    dir: &Path,
    identity: &Identity,
    created_at_estimated: bool,
) -> Result<()> {
    let record = Record {
        meta: meta_of(identity, created_at_estimated),
        private_key_pkcs8: encode_key(&identity.signing_key)?,
    };
    replace_record(dir, &serde_json::to_vec_pretty(&record)?)
}

/// Replace `identity.json` with a protected one that was checked to open.
pub(super) fn write_sealed(
    dir: &Path,
    identity: &Identity,
    created_at_estimated: bool,
    unlocked: &seal::Unlocked,
) -> Result<()> {
    let key = zeroize::Zeroizing::new(encode_key(&identity.signing_key)?);
    let record = SealedRecord {
        meta: meta_of(identity, created_at_estimated),
        sealed_key: unlocked.seal(key.as_bytes())?,
    };
    let bytes = serde_json::to_vec_pretty(&record)?;
    parse_sealed(&bytes)
        .context("encoding the protected key")?
        .open_with(unlocked)?;
    replace_record(dir, &bytes)
}

fn replace_record(dir: &Path, bytes: &[u8]) -> Result<()> {
    crate::statefile::create_private_dir(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    // Make the identity directory durable before replacing its record.
    if let Some(parent) = dir.parent() {
        sync_dir(parent).with_context(|| format!("flushing {}", parent.display()))?;
    }
    write_file(&dir.join(RECORD), bytes).context("could not confirm that the identity was saved")
}

/// The files of earlier releases while the key is protected.
pub(super) fn write_placeholder(
    dir: &Path,
    identity: &Identity,
    created_at_estimated: bool,
) -> Result<()> {
    write_file(&dir.join(KEY), PLACEHOLDER)?;
    let meta = meta_of(identity, created_at_estimated);
    write_file(&dir.join(META), &serde_json::to_vec_pretty(&meta)?)
}

pub(super) fn write_legacy(
    dir: &Path,
    identity: &Identity,
    created_at_estimated: bool,
) -> Result<()> {
    write_file(
        &dir.join(KEY),
        encode_key(&identity.signing_key)?.as_bytes(),
    )?;
    let meta = meta_of(identity, created_at_estimated);
    write_file(&dir.join(META), &serde_json::to_vec_pretty(&meta)?)
}

/// Copy `files` into `preserved/<content hash>/`; repeating it adds nothing.
pub(super) fn preserve(dir: &Path, files: &[(&str, Option<&[u8]>)]) -> Result<PathBuf> {
    let mut hasher = Sha256::new();
    for (name, bytes) in files {
        if let Some(bytes) = bytes {
            hasher.update(name.as_bytes());
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
        }
    }
    let id: String = hasher
        .finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    let root = dir.join("preserved");
    let target = root.join(id);
    crate::statefile::create_private_dir(&target)
        .with_context(|| format!("creating {}", target.display()))?;
    for (name, bytes) in files {
        if let Some(bytes) = bytes {
            write_file(&target.join(name), bytes)?;
        }
    }
    sync_dir(&root)?;
    sync_dir(dir)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::super::{backup, load_or_create_in};
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!(
                "mistl-identity-store-{:016x}",
                rand::random::<u64>()
            )))
        }

        fn read(&self, name: &str) -> Vec<u8> {
            std::fs::read(self.0.join(name)).unwrap()
        }

        fn write(&self, name: &str, bytes: &[u8]) {
            write_file(&self.0.join(name), bytes).unwrap();
        }

        fn remove(&self, name: &str) {
            std::fs::remove_file(self.0.join(name)).unwrap();
        }

        /// The files exactly as an earlier release leaves them.
        fn legacy(identity: &Identity) -> Self {
            let dir = Self::new();
            write_legacy(&dir.0, identity, false).unwrap();
            dir
        }

        fn preserved(&self, name: &str, bytes: &[u8]) -> bool {
            std::fs::read_dir(self.0.join("preserved")).is_ok_and(|entries| {
                entries
                    .flatten()
                    .any(|entry| std::fs::read(entry.path().join(name)).is_ok_and(|b| b == bytes))
            })
        }

        /// Loading and "load or create" both yield `expected`, and afterwards
        /// every on-disk form agrees on it.
        fn assert_identity(&self, expected: &Identity) {
            let loaded = load_identity_in(&self.0).unwrap().unwrap();
            assert_eq!(loaded.did(), expected.did());
            let again = load_or_create_in(&self.0, None).unwrap();
            assert_eq!(again.did(), expected.did());
            let record = parse_record(&self.read(RECORD)).unwrap();
            assert_eq!(record.identity.did(), expected.did());
            let copy = parse_pair(Some(&self.read(KEY)), Some(&self.read(META))).unwrap();
            assert_eq!(copy.identity.did(), expected.did());
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn key_bytes(identity: &Identity) -> Vec<u8> {
        encode_key(&identity.signing_key).unwrap().into_bytes()
    }

    fn write_backup(dir: &TestDir, stamp: &str, identity: &Identity) {
        write_legacy(&dir.0.join("backup").join(stamp), identity, false).unwrap();
    }

    #[test]
    fn creation_stores_record_legacy_copy_and_profile_once() {
        let dir = TestDir::new();
        let created = load_or_create_in(&dir.0, Some("Ada".into())).unwrap();
        dir.assert_identity(&created);
        let profile: Profile = serde_json::from_slice(&dir.read("profile.json")).unwrap();
        assert_eq!(profile.display_name.as_deref(), Some("Ada"));
        assert!(!dir.0.join("preserved").exists());
    }

    #[test]
    fn creation_stopped_before_commit_starts_over_and_keeps_the_profile() {
        let dir = TestDir::new();
        dir.write("profile.json", br#"{"display_name":"Ada"}"#);
        dir.write("identity.0123456789abcdef.tmp", b"{\"did\":");
        let created = load_or_create_in(&dir.0, Some("Other".into())).unwrap();
        dir.assert_identity(&created);
        assert_eq!(dir.read("profile.json"), br#"{"display_name":"Ada"}"#);
    }

    #[test]
    fn replacement_stopped_before_commit_keeps_the_old_identity() {
        let (old, new) = (for_test(), for_test());
        let dir = TestDir::new();
        commit(&dir.0, &old, None).unwrap();
        let other = TestDir::new();
        commit(&other.0, &new, None).unwrap();
        // The complete new record, not yet renamed into place.
        dir.write("identity.0123456789abcdef.tmp", &other.read(RECORD));
        dir.assert_identity(&old);
    }

    #[test]
    fn replacement_stopped_after_commit_uses_the_new_identity() {
        let (old, new) = (for_test(), for_test());
        // Legacy copy untouched, then only its key replaced.
        for key_replaced in [false, true] {
            let dir = TestDir::new();
            commit(&dir.0, &old, None).unwrap();
            write_record(&dir.0, &new, false).unwrap();
            if key_replaced {
                dir.write(KEY, &key_bytes(&new));
            }
            let replaced_key = dir.read(KEY);
            dir.assert_identity(&new);
            assert!(dir.preserved(KEY, &replaced_key));
        }
    }

    #[test]
    fn damaged_record_falls_back_to_the_legacy_pair() {
        let (old, other) = (for_test(), for_test());
        let mismatched = serde_json::to_vec(&Record {
            meta: meta_of(&old, false),
            private_key_pkcs8: encode_key(&other.signing_key).unwrap(),
        })
        .unwrap();
        for damaged in [b"".to_vec(), b"{broken".to_vec(), mismatched] {
            let dir = TestDir::new();
            commit(&dir.0, &old, None).unwrap();
            dir.write(RECORD, &damaged);
            dir.assert_identity(&old);
            assert!(dir.preserved(RECORD, &damaged));
        }
    }

    #[test]
    fn legacy_pair_is_migrated_without_rewriting_it() {
        let identity = for_test();
        let dir = TestDir::legacy(&identity);
        let (key, meta) = (dir.read(KEY), dir.read(META));
        dir.assert_identity(&identity);
        assert_eq!(dir.read(KEY), key);
        assert_eq!(dir.read(META), meta);
        let loaded = load_identity_in(&dir.0).unwrap().unwrap();
        assert_eq!(loaded.created_at(), identity.created_at());
        assert!(!dir.0.join("preserved").exists());
    }

    #[test]
    fn legacy_metadata_is_repaired_even_when_the_did_matches() {
        let identity = for_test();
        let dir = TestDir::legacy(&identity);
        write_record(&dir.0, &identity, true).unwrap();
        for (created_at, estimated) in [
            ("2000-01-01T00:00:00Z", true),
            (identity.created_at(), false),
        ] {
            let mut stale = meta_of(&identity, estimated);
            stale.created_at = created_at.to_string();
            let bytes = serde_json::to_vec(&stale).unwrap();
            dir.write(META, &bytes);

            dir.assert_identity(&identity);
            assert!(dir.preserved(META, &bytes));
            let repaired: IdentityMeta = serde_json::from_slice(&dir.read(META)).unwrap();
            assert_eq!(repaired.created_at, identity.created_at());
            assert!(repaired.created_at_estimated);
        }
        dir.remove(RECORD);
        let recovered = load_identity_in(&dir.0).unwrap().unwrap();
        assert_eq!(recovered.created_at(), identity.created_at());
        assert!(
            parse_record(&dir.read(RECORD))
                .unwrap()
                .created_at_estimated
        );
    }

    #[test]
    fn legacy_key_without_usable_meta_is_kept_and_meta_rebuilt() {
        let identity = for_test();
        for damaged in [None, Some(&b"{broken"[..])] {
            let dir = TestDir::legacy(&identity);
            match damaged {
                Some(bytes) => dir.write(META, bytes),
                None => dir.remove(META),
            }
            let key = dir.read(KEY);
            dir.assert_identity(&identity);
            assert_eq!(dir.read(KEY), key);
            let meta: IdentityMeta = serde_json::from_slice(&dir.read(META)).unwrap();
            assert!(meta.created_at_estimated);
            assert!(chrono::DateTime::parse_from_rfc3339(&meta.created_at).is_ok());
        }
    }

    #[test]
    fn half_replaced_legacy_pair_returns_to_the_backed_up_identity() {
        let (old, new, older) = (for_test(), for_test(), for_test());
        let dir = TestDir::legacy(&old);
        write_backup(&dir, "20260101T000000Z", &old);
        // A newer, unrelated backup must not win over the one meta names.
        write_backup(&dir, "20260201T000000Z", &older);
        dir.write(KEY, &key_bytes(&new));
        dir.assert_identity(&old);
        assert!(dir.preserved(KEY, &key_bytes(&new)));
        dir.remove(RECORD);
        dir.write(KEY, &key_bytes(&new));
        dir.write(
            META,
            &serde_json::to_vec(&json!({ "did": old.did() })).unwrap(),
        );
        dir.assert_identity(&old);
    }

    #[test]
    fn half_replaced_legacy_pair_without_backup_keeps_the_key() {
        let (old, new) = (for_test(), for_test());
        let dir = TestDir::legacy(&old);
        dir.write(KEY, &key_bytes(&new));
        dir.assert_identity(&new);
    }

    #[test]
    fn half_replaced_legacy_pair_uses_the_backup_key_named_by_surviving_metadata() {
        let (previous, replacement, unrelated) = (for_test(), for_test(), for_test());
        let dir = TestDir::legacy(&previous);
        dir.write(
            "backup/20260101T000000Z/key.pkcs8.b64",
            &key_bytes(&previous),
        );
        write_backup(&dir, "20260201T000000Z", &unrelated);
        dir.write(KEY, &key_bytes(&replacement));

        dir.assert_identity(&previous);
        let recovered = load_identity_in(&dir.0).unwrap().unwrap();
        assert_eq!(recovered.created_at(), previous.created_at());
        assert!(dir.preserved(KEY, &key_bytes(&replacement)));
    }

    #[test]
    fn damaged_key_is_restored_from_the_newest_backup() {
        let (older, newer) = (for_test(), for_test());
        let dir = TestDir::new();
        write_backup(&dir, "20260101T000000Z", &older);
        write_backup(&dir, "20260201T000000Z", &newer);
        dir.write(KEY, b"damaged");
        dir.assert_identity(&newer);
        assert!(dir.preserved(KEY, b"damaged"));
    }

    #[test]
    fn unfinished_backup_is_ignored_during_recovery() {
        let (previous, staged) = (for_test(), for_test());
        let dir = TestDir::new();
        write_backup(&dir, "20260101T000000Z", &previous);
        write_legacy(&dir.0.join("backup").join(".pending.tmp"), &staged, false).unwrap();
        dir.assert_identity(&previous);
    }

    #[test]
    fn metadata_in_a_backup_prevents_generating_a_new_identity() {
        let dir = TestDir::new();
        let meta = "backup/20260101T000000Z/meta.json";
        dir.write(meta, b"{}");
        let error = load_or_create_in(&dir.0, None).err().unwrap();
        assert!(error.to_string().contains("refusing to generate a new one"));
        assert_eq!(dir.read(meta), b"{}");
        assert!(!dir.0.join(RECORD).exists());
        assert!(!dir.0.join("preserved").exists());
    }

    #[test]
    fn read_error_on_the_record_does_not_fall_back_to_the_legacy_key() {
        let identity = for_test();
        let dir = TestDir::legacy(&identity);
        std::fs::create_dir(dir.0.join(RECORD)).unwrap();
        assert!(load_identity_in(&dir.0).is_err());
        assert!(dir.0.join(RECORD).is_dir());
        assert!(!dir.0.join("preserved").exists());
    }

    #[test]
    fn unrecoverable_files_are_copied_and_never_replaced_by_a_new_key() {
        for (name, bytes) in [
            (KEY, &b"damaged"[..]),
            (META, &b"{}"[..]),
            (RECORD, &b"{broken"[..]),
        ] {
            let dir = TestDir::new();
            dir.write(name, bytes);
            for _ in 0..2 {
                assert!(load_identity_in(&dir.0).is_err());
                assert!(load_or_create_in(&dir.0, None).is_err());
            }
            assert_eq!(dir.read(name), bytes);
            assert!(dir.preserved(name, bytes));
            for other in [KEY, META, RECORD] {
                assert_eq!(dir.0.join(other).exists(), other == name);
            }
        }
    }

    #[test]
    fn record_wins_over_a_different_legacy_pair_and_keeps_its_key() {
        let (current, foreign) = (for_test(), for_test());
        let dir = TestDir::new();
        commit(&dir.0, &current, None).unwrap();
        write_legacy(&dir.0, &foreign, false).unwrap();
        dir.assert_identity(&current);
        assert!(dir.preserved(KEY, &key_bytes(&foreign)));
    }

    #[test]
    fn import_dry_run_and_refusal_do_not_repair_damaged_files() {
        let (old, new) = (for_test(), for_test());
        let dir = TestDir::legacy(&old);
        dir.remove(META);
        assert_eq!(
            backup::import_into(&dir.0, &new, false, true).unwrap()["previous_did"],
            old.did()
        );
        assert!(backup::import_into(&dir.0, &new, false, false).is_err());
        assert!(!dir.0.join(META).exists());
        assert!(!dir.0.join(RECORD).exists());

        let result = backup::import_into(&dir.0, &new, true, false).unwrap();
        let saved = PathBuf::from(result["backup_dir"].as_str().unwrap());
        assert_eq!(std::fs::read(saved.join(KEY)).unwrap(), key_bytes(&old));
        dir.assert_identity(&new);
    }
}
