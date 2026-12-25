//! `key.protect` / `key.unprotect`: moving the stored root key, and every
//! older copy of it, between plain files and [`seal`].
//!
//! Plain files are removed only here, on request: that cannot be undone if
//! the key store is lost, and releases before this one cannot read the result.

use std::path::{Path, PathBuf};

use super::seal::{Method, Sealed, Unlocked};
use super::store::{self, State};
use super::*;
use crate::update::{relative_name, saved_identity_dirs, state_format};

const SEALED: &str = "sealed";

pub(super) fn handle(dir: &Path, cmd: &str, args: &Value) -> Result<Value> {
    if cmd != "key.protection" && args.get("confirm").and_then(Value::as_bool) != Some(true) {
        bail!("this rewrites the stored key; pass confirm=true");
    }
    let _guard = store::lock();
    let result = match cmd {
        "key.protection" => return status(dir),
        "key.protect" => {
            let method = match args.get("method").and_then(Value::as_str) {
                Some(name) => Method::parse(name)?,
                None => None,
            };
            protect(dir, method)
        }
        "key.unprotect" => unprotect(dir),
        _ => bail!("unknown identity command: {cmd}"),
    };
    // Also after a failure, which may have come before or after the change.
    if let Err(error) = state_format::settle(data_dir(dir)?) {
        tracing::warn!(error = %format!("{error:#}"), "could not record the state format");
    }
    result?;
    status(dir)
}

fn data_dir(dir: &Path) -> Result<&Path> {
    dir.parent().context("identity/ has no data directory")
}

fn status(dir: &Path) -> Result<Value> {
    let (did, method) = match store::inspect(dir)? {
        State::Empty => (None, None),
        State::Found(stored, _) => (Some(stored.identity.did().to_owned()), None),
        State::Sealed(record) => (
            Some(record.did().to_owned()),
            Some(record.sealed_key.protector.method.name()),
        ),
        State::Unrecoverable => return Err(store::unrecoverable(dir, false)),
    };
    let data = data_dir(dir)?;
    let plain: Vec<String> = plain_files(dir)?
        .iter()
        .map(|path| {
            path.strip_prefix(data)
                .map_or_else(|_| path.display().to_string(), relative_name)
        })
        .collect();
    Ok(json!({
        "did": did, "protected": method.is_some() && plain.is_empty(),
        "method": method, "plain_files": plain,
    }))
}

/// Protected form first, read back and compared, and only then are the plain
/// files removed. Repeating it completes an interrupted run.
fn protect(dir: &Path, method: Option<Method>) -> Result<()> {
    let (stored, unlocked) = match store::inspect(dir)? {
        State::Empty => bail!("there is no identity yet"),
        State::Unrecoverable => return Err(store::unrecoverable(dir, true)),
        State::Found(stored, source) => {
            store::repair(dir, &stored, source)?;
            let unlocked = Unlocked::create(method)?;
            state_format::require_protected_key(data_dir(dir)?)?;
            store::write_sealed(
                dir,
                &stored.identity,
                stored.created_at_estimated,
                &unlocked,
            )?;
            (stored, unlocked)
        }
        State::Sealed(record) => {
            let protector = &record.sealed_key.protector;
            if method.is_some_and(|method| method != protector.method) {
                bail!(
                    "the key is already protected by {}; run `mistl key unprotect` first",
                    protector.method.name()
                );
            }
            state_format::require_protected_key(data_dir(dir)?)?;
            let unlocked = protector
                .unlock()
                .context("the key store does not return the key; plain files were kept")?;
            (record.open_with(&unlocked)?, unlocked)
        }
    };
    // What is on the disk, through the key store, before any removal.
    let saved = match store::inspect(dir)? {
        State::Sealed(record) => {
            record
                .open_with(&record.sealed_key.protector.unlock()?)?
                .identity
        }
        _ => bail!("the protected key was not saved; plain files were kept"),
    };
    if saved.signing_key != stored.identity.signing_key {
        bail!("the protected key differs; plain files were kept");
    }

    let current = dir.join(store::KEY);
    if let Some(bytes) = store::read_optional(&current)?
        && bytes != store::PLACEHOLDER
        && !store::is_copy_of(&bytes, &stored.identity)
    {
        // Another identity, written by an earlier release: protected below.
        store::preserve(dir, &[(store::KEY, Some(&bytes))])?;
    }
    store::write_placeholder(dir, &stored.identity, stored.created_at_estimated)?;
    for path in plain_files(dir)? {
        seal_file(&path, &unlocked)?;
    }
    Ok(())
}

fn seal_file(path: &Path, unlocked: &Unlocked) -> Result<()> {
    let bytes = zeroize::Zeroizing::new(
        std::fs::read(path).with_context(|| format!("reading {}", path.display()))?,
    );
    let target = sealed_path(path);
    store::write_file(
        &target,
        &serde_json::to_vec_pretty(&unlocked.seal(&bytes)?)?,
    )?;
    let saved: Sealed = serde_json::from_slice(&std::fs::read(&target)?)?;
    if *unlocked.open(&saved)? != *bytes {
        bail!("{} was not saved correctly", target.display());
    }
    remove(path)
}

/// Back to plain files, for a move to an earlier release.
fn unprotect(dir: &Path) -> Result<()> {
    match store::inspect(dir)? {
        State::Empty => bail!("there is no identity yet"),
        State::Unrecoverable => return Err(store::unrecoverable(dir, true)),
        State::Found(..) => {}
        State::Sealed(record) => {
            let stored = store::open_sealed(dir, &record)?;
            store::write_record(dir, &stored.identity, stored.created_at_estimated)?;
            store::write_legacy(dir, &stored.identity, stored.created_at_estimated)?;
        }
    }
    for path in files(dir)? {
        if path.extension().is_none_or(|extension| extension != SEALED) {
            continue;
        }
        let restored = path.with_extension("");
        let result = (|| -> Result<()> {
            let sealed: Sealed = serde_json::from_slice(&std::fs::read(&path)?)?;
            let bytes = sealed.protector.unlock()?.open(&sealed)?;
            store::write_file(&restored, &bytes)?;
            remove(&path)
        })();
        if let Err(error) = result {
            tracing::warn!(path = %path.display(), error = %format!("{error:#}"),
                "an old copy stays protected");
        }
    }
    Ok(())
}

pub(super) fn sealed_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(SEALED);
    name.into()
}

pub(super) fn remove(path: &Path) -> Result<()> {
    std::fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?;
    if let Some(parent) = path.parent() {
        store::sync_dir(parent)?;
    }
    Ok(())
}

/// By name: see [`plain_files`]. Includes the protected forms.
pub(super) fn may_hold_key(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    ["key.", "identity.", sidecar::PREFIX]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Files that hold, or held, a key in plain form: the record, the copy for
/// earlier releases, their backups, the vault codes, what an interrupted write
/// left, and copies of all these in the updater's snapshots.
fn plain_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut paths = files(dir)?;
    for saved in saved_identity_dirs(data_dir(dir)?)? {
        paths.extend(files(&saved)?);
    }
    for path in paths {
        if !path.file_name().is_some_and(may_hold_key)
            || path
                .extension()
                .is_some_and(|extension| extension == SEALED)
        {
            continue;
        }
        let bytes = zeroize::Zeroizing::new(
            std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?,
        );
        if *bytes != store::PLACEHOLDER && store::parse_sealed(&bytes).is_none() {
            found.push(path);
        }
    }
    Ok(found)
}

/// Every file under `dir`, sorted. Links are not followed.
fn files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_owned()];
    while let Some(dir) = pending.pop() {
        let entries =
            std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?;
        for entry in entries {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                found.push(entry.path());
            }
        }
    }
    found.sort();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::pkcs8::EncodePrivateKey;

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            let name = format!("mistl-identity-protect-{:016x}", rand::random::<u64>());
            Self(std::env::temp_dir().join(name).join("identity"))
        }

        fn with(identity: &Identity) -> Self {
            let dir = Self::new();
            store::commit(&dir.0, identity, None).unwrap();
            dir
        }

        fn protected(identity: &Identity) -> Self {
            let dir = Self::with(identity);
            protect(&dir.0, Some(Method::Test)).unwrap();
            dir
        }

        fn data(&self) -> &Path {
            self.0.parent().unwrap()
        }

        /// What releases before this one look at in their state check.
        fn format(&self) -> u64 {
            let bytes = std::fs::read(self.data().join("state-format.json")).unwrap();
            serde_json::from_slice::<Value>(&bytes).unwrap()["format"]
                .as_u64()
                .unwrap()
        }

        fn write(&self, name: &str, bytes: &[u8]) {
            store::write_file(&self.0.join(name), bytes).unwrap();
        }

        fn read(&self, name: &str) -> Vec<u8> {
            std::fs::read(self.0.join(name)).unwrap()
        }

        fn load(&self) -> Result<String> {
            Ok(load_or_create_in(&self.0, None)?.did().to_owned())
        }

        fn break_store(&self) {
            let record = store::parse_sealed(&self.read(store::RECORD)).unwrap();
            seal::tests::break_store(&record.sealed_key);
        }

        /// Searches every file, whatever its name, for the key in any form.
        fn assert_no_plain(&self, identities: &[&Identity]) {
            for path in files(self.data()).unwrap() {
                let bytes = std::fs::read(&path).unwrap();
                let text = String::from_utf8_lossy(&bytes);
                for identity in identities {
                    let seed = identity.signing_key.to_bytes();
                    let encoded = key_file(identity);
                    // Base64 of the seed at each alignment, without the ends.
                    let shifted = (0..3).map(|n| {
                        use base64::Engine as _;
                        let text = base64::engine::general_purpose::STANDARD
                            .encode([&vec![0; n][..], &seed].concat());
                        text[4..40].to_owned()
                    });
                    let found = bytes.windows(32).any(|part| part == seed)
                        || text.contains(&hex::encode(seed))
                        || text.contains(encoded.trim())
                        || shifted.into_iter().any(|part| text.contains(&part));
                    assert!(!found, "plain key in {}", path.display());
                }
            }
            assert_eq!(plain_files(&self.0).unwrap(), Vec::<PathBuf>::new());
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.data());
        }
    }

    fn key_file(identity: &Identity) -> String {
        use base64::Engine as _;
        let der = identity.signing_key.to_pkcs8_der().unwrap();
        base64::engine::general_purpose::STANDARD.encode(der.as_bytes())
    }

    #[test]
    fn protecting_leaves_no_plain_key_and_keeps_every_copy() {
        let (older, own, foreign) = (for_test(), for_test(), for_test());
        let dir = Dir::with(&older);
        backup::import_into(&dir.0, &own, true, false).unwrap();
        // What an earlier release and an interrupted write leave behind.
        dir.write(
            "preserved/0011/key.pkcs8.b64",
            key_file(&foreign).as_bytes(),
        );
        dir.write("key.pkcs8.0123456789abcdef.tmp", key_file(&own).as_bytes());
        dir.write(
            "backup/.0123.tmp/key.pkcs8.b64",
            key_file(&older).as_bytes(),
        );
        dir.write(store::KEY, key_file(&foreign).as_bytes());
        assert_eq!(status(&dir.0).unwrap()["protected"], false);

        protect(&dir.0, Some(Method::Test)).unwrap();
        dir.assert_no_plain(&[&older, &own, &foreign]);
        let shown = status(&dir.0).unwrap();
        assert_eq!(shown["protected"], true);
        assert_eq!(shown["method"], "test");
        assert_eq!(dir.load().unwrap(), own.did());
        dir.assert_no_plain(&[&older, &own, &foreign]);
        protect(&dir.0, None).unwrap();

        unprotect(&dir.0).unwrap();
        assert_eq!(dir.load().unwrap(), own.did());
        assert_eq!(dir.read(store::KEY), key_file(&own).as_bytes());
        assert_eq!(
            dir.read("preserved/0011/key.pkcs8.b64"),
            key_file(&foreign).as_bytes()
        );
        assert!(
            files(&dir.0)
                .unwrap()
                .iter()
                .all(|f| f.extension().unwrap() != SEALED)
        );
    }

    #[test]
    fn protecting_covers_the_copies_in_update_snapshots() {
        let (older, own) = (for_test(), for_test());
        let dir = Dir::with(&own);
        // Published, left over, and interrupted snapshots of an earlier release.
        let saved = [
            "../update-backup/state/files-00/data/identity",
            "../update-backup/state/files-11/data/identity",
            "../update-backup/.state-tmp/data/identity",
        ];
        for at in saved {
            for name in [store::RECORD, store::KEY, store::META] {
                dir.write(&format!("{at}/{name}"), &dir.read(name));
            }
            let backup = format!("{at}/backup/20260101T000000Z/key.pkcs8.b64");
            dir.write(&backup, key_file(&older).as_bytes());
            dir.write(&format!("{at}/vault.json"), b"dummy code");
        }
        protect(&dir.0, Some(Method::Test)).unwrap();
        dir.assert_no_plain(&[&older, &own]);
        for path in files(dir.data()).unwrap() {
            let bytes = std::fs::read(&path).unwrap();
            assert!(!bytes.windows(10).any(|part| part == b"dummy code"));
        }

        // One that turns up later is reported, and handled by a second run.
        let late = format!("{}/{}", saved[0], store::KEY);
        dir.write(&late, key_file(&own).as_bytes());
        let shown = status(&dir.0).unwrap();
        assert_eq!(shown["protected"], false);
        assert_eq!(
            shown["plain_files"],
            json!(["update-backup/state/files-00/data/identity/key.pkcs8.b64"])
        );
        protect(&dir.0, None).unwrap();
        dir.assert_no_plain(&[&older, &own]);
        assert_eq!(status(&dir.0).unwrap()["protected"], true);

        // Going back to plain files does not put them into snapshots again.
        unprotect(&dir.0).unwrap();
        for at in saved {
            assert!(!dir.0.join(at).join(store::KEY).exists());
            assert!(sealed_path(&dir.0.join(at).join(store::KEY)).exists());
        }
    }

    #[test]
    fn a_failed_protection_leaves_the_copies_in_update_snapshots() {
        let own = for_test();
        let dir = Dir::with(&own);
        let saved = "../update-backup/state/files-00/data/identity/key.pkcs8.b64";
        dir.write(saved, key_file(&own).as_bytes());
        let before = files(dir.data()).unwrap();
        temp_env::with_var_unset(seal::PASSPHRASE_FILE, || {
            assert!(protect(&dir.0, Some(Method::Passphrase)).is_err());
        });
        assert_eq!(files(dir.data()).unwrap(), before);
        assert_eq!(dir.read(saved), key_file(&own).as_bytes());

        // The key store is lost before a second run gets to a late copy.
        protect(&dir.0, Some(Method::Test)).unwrap();
        dir.write(saved, key_file(&own).as_bytes());
        dir.break_store();
        assert!(protect(&dir.0, None).is_err());
        assert_eq!(dir.read(saved), key_file(&own).as_bytes());
    }

    #[cfg(unix)]
    #[test]
    fn protecting_does_not_follow_links_out_of_update_snapshots() {
        let own = for_test();
        let dir = Dir::with(&own);
        let key = key_file(&own);
        // Somebody else's files: a whole snapshot, its data, its identity.
        let links = [
            ("state/files-00", "a"),
            ("state/files-11/data", "b"),
            ("state/files-22/data/identity", "c"),
        ];
        let outside = Dir::new();
        for (at, name) in links {
            let target = outside.data().join(name);
            for inside in ["data/identity", "identity", "."] {
                store::write_file(&target.join(inside).join(store::KEY), key.as_bytes()).unwrap();
            }
            let link = dir.data().join("update-backup").join(at);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&target, &link).unwrap();
        }
        let before = files(outside.data()).unwrap();
        assert_eq!(before.len(), 9);
        protect(&dir.0, Some(Method::Test)).unwrap();
        dir.assert_no_plain(&[&own]);
        assert_eq!(files(outside.data()).unwrap(), before);
        for path in before {
            assert_eq!(std::fs::read(path).unwrap(), key.as_bytes());
        }
    }

    #[test]
    fn the_state_format_is_raised_only_while_the_key_is_protected() {
        let dir = Dir::with(&for_test());
        let run = |cmd: &str, method: &str| {
            handle(&dir.0, cmd, &json!({"confirm": true, "method": method}))
        };
        run("key.protection", "test").unwrap();
        assert!(!dir.data().join("state-format.json").exists());
        run("key.protect", "test").unwrap();
        assert_eq!(dir.format(), 2);
        run("key.unprotect", "test").unwrap();
        assert_eq!(dir.format(), 1);
        // Nothing was protected, so nothing is refused.
        temp_env::with_var_unset(seal::PASSPHRASE_FILE, || {
            assert!(run("key.protect", "passphrase").is_err());
        });
        assert_eq!(dir.format(), 1);
        // Without the mark, the key stays plain.
        dir.write("../state-format.json", b"{broken");
        assert!(run("key.protect", "test").is_err());
        assert!(!store::is_protected(&dir.0).unwrap());
        // A key protected before the mark existed gets it at the next start.
        dir.write("../state-format.json", br#"{"format":1,"written_by":"0"}"#);
        run("key.protect", "test").unwrap();
        dir.write("../state-format.json", br#"{"format":1,"written_by":"0"}"#);
        assert_eq!(state_format::settle(dir.data()).unwrap(), 2);
        assert_eq!(dir.format(), 2);
        // Also when the protected record is gone and only the note is left.
        std::fs::remove_file(dir.0.join(store::RECORD)).unwrap();
        assert_eq!(state_format::settle(dir.data()).unwrap(), 2);
    }

    #[test]
    fn a_broken_key_store_never_changes_the_did() {
        let (older, own) = (for_test(), for_test());
        let dir = Dir::with(&own);
        // Dated in the past: the import below makes a backup of its own.
        let key = key_file(&older);
        dir.write("backup/20260101T000000Z/key.pkcs8.b64", key.as_bytes());
        protect(&dir.0, Some(Method::Test)).unwrap();
        let before = dir.read(store::RECORD);
        dir.break_store();
        for _ in 0..2 {
            let error = dir.load().unwrap_err().to_string();
            assert!(error.contains(own.did()) && error.contains("No new key was created"));
        }
        assert!(protect(&dir.0, None).is_err());
        assert!(unprotect(&dir.0).is_err());
        assert_eq!(dir.read(store::RECORD), before);
        assert_eq!(status(&dir.0).unwrap()["did"], own.did());

        // An export of the same identity brings it back, still protected.
        let result = backup::import_into(&dir.0, &own, false, false).unwrap();
        assert_eq!(result["changed"], true);
        assert_eq!(dir.load().unwrap(), own.did());
        dir.assert_no_plain(&[&older, &own]);
    }

    #[test]
    fn a_damaged_or_missing_record_does_not_bring_back_an_older_identity() {
        let (older, own) = (for_test(), for_test());
        for damaged in [None, Some(&b"{broken"[..]), Some(b"")] {
            let dir = Dir::protected(&own);
            // A backup that is plain because an earlier release made it.
            dir.write(
                "backup/20260101T000000Z/key.pkcs8.b64",
                key_file(&older).as_bytes(),
            );
            match damaged {
                Some(bytes) => dir.write(store::RECORD, bytes),
                None => std::fs::remove_file(dir.0.join(store::RECORD)).unwrap(),
            }
            assert!(dir.load().unwrap_err().to_string().contains("refusing"));
            assert_eq!(dir.read(store::KEY), store::PLACEHOLDER);
        }
    }

    #[test]
    fn an_interrupted_run_keeps_the_did_and_can_be_repeated() {
        let own = for_test();
        // Stopped after the protected record, before the plain copy went.
        for broken in [false, true] {
            let dir = Dir::with(&own);
            let (key, meta) = (dir.read(store::KEY), dir.read(store::META));
            protect(&dir.0, Some(Method::Test)).unwrap();
            dir.write(store::KEY, &key);
            dir.write(store::META, &meta);
            if broken {
                dir.break_store();
            }
            assert_eq!(dir.load().unwrap(), own.did());
            let shown = status(&dir.0).unwrap();
            assert_eq!(shown["protected"], false);
            assert_eq!(
                shown["plain_files"],
                json!([format!("identity/{}", store::KEY)])
            );
            // The only readable copy is never removed.
            assert_eq!(protect(&dir.0, None).is_err(), broken);
            assert_eq!(dir.read(store::KEY) == key, broken);
            if broken {
                unprotect(&dir.0).unwrap();
            }
            assert_eq!(dir.load().unwrap(), own.did());
        }
    }

    #[test]
    fn an_unusable_key_store_changes_nothing() {
        let own = for_test();
        let dir = Dir::with(&own);
        let before: Vec<_> = [store::RECORD, store::KEY, store::META]
            .map(|name| dir.read(name))
            .into();
        temp_env::with_var_unset(seal::PASSPHRASE_FILE, || {
            assert!(protect(&dir.0, Some(Method::Passphrase)).is_err());
        });
        for (name, bytes) in [store::RECORD, store::KEY, store::META].iter().zip(before) {
            assert_eq!(dir.read(name), bytes);
        }
        assert!(handle(&dir.0, "key.protect", &json!({"method": "test"})).is_err());
        assert_eq!(status(&dir.0).unwrap()["protected"], false);
    }

    #[test]
    fn replacing_a_protected_identity_keeps_it_protected() {
        let (own, next) = (for_test(), for_test());
        let dir = Dir::protected(&own);
        assert!(backup::import_into(&dir.0, &next, false, false).is_err());
        let result = backup::import_into(&dir.0, &next, true, false).unwrap();
        assert_eq!(result["previous_did"], own.did());
        assert_eq!(dir.load().unwrap(), next.did());
        dir.assert_no_plain(&[&own, &next]);
        // The backup is the protected record itself: copying it back works.
        let saved = PathBuf::from(result["backup_dir"].as_str().unwrap());
        dir.write(
            store::RECORD,
            &std::fs::read(saved.join(store::RECORD)).unwrap(),
        );
        assert_eq!(dir.load().unwrap(), own.did());
    }

    #[test]
    fn earlier_releases_find_a_key_file_they_cannot_read() {
        use base64::Engine as _;
        let dir = Dir::protected(&for_test());
        let text = String::from_utf8(dir.read(store::KEY)).unwrap();
        assert!(
            base64::engine::general_purpose::STANDARD
                .decode(text.trim())
                .is_err()
        );
        assert!(dir.0.join(store::META).exists());
        let record: Value = serde_json::from_slice(&dir.read(store::RECORD)).unwrap();
        assert!(record.get("private_key_pkcs8").is_none());
    }
}
