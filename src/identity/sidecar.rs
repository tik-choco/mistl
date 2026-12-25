//! Further secrets next to the root key, protected the same way: plain while
//! the key is plain, sealed with its key store once it is protected. `key
//! protect` and `key unprotect` convert them along with the key.

use zeroize::Zeroizing;

use super::store::{self, State};
use super::*;

/// Names of these files start with this, which is how [`protect`] finds them.
pub(super) const PREFIX: &str = "vault.";

type Secret = Zeroizing<Vec<u8>>;

/// The saved forms of `name`: none, one, or both after an interrupted
/// conversion or write; then the caller picks the newer one.
pub(crate) fn load(name: &str) -> Result<Vec<Secret>> {
    load_in(&identity_dir()?, name)
}

pub(crate) fn exists(name: &str) -> bool {
    config::data_dir().is_ok_and(|dir| {
        let path = dir.join("identity").join(name);
        path.exists() || protect::sealed_path(&path).exists()
    })
}

pub(crate) fn save(name: &str, bytes: &[u8]) -> Result<()> {
    save_in(&identity_dir()?, name, bytes)
}

fn load_in(dir: &Path, name: &str) -> Result<Vec<Secret>> {
    let _guard = store::lock();
    let path = dir.join(name);
    let mut found = Vec::new();
    if let Some(bytes) = store::read_optional(&protect::sealed_path(&path))? {
        let sealed: seal::Sealed =
            serde_json::from_slice(&bytes).with_context(|| format!("{name} is damaged"))?;
        let unlocked = sealed
            .protector
            .unlock()
            .with_context(|| format!("{name} is locked. {}", sealed.protector.hint()))?;
        found.push(unlocked.open(&sealed)?);
    }
    found.extend(store::read_optional(&path)?.map(Zeroizing::new));
    Ok(found)
}

fn save_in(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    debug_assert!(name.starts_with(PREFIX));
    let _guard = store::lock();
    let plain = dir.join(name);
    let sealed = protect::sealed_path(&plain);
    let stale = match store::inspect(dir)? {
        State::Sealed(record) => {
            let unlocked = record.sealed_key.protector.unlock()?;
            let bytes = serde_json::to_vec_pretty(&unlocked.seal(bytes)?)?;
            store::write_file(&sealed, &bytes)?;
            plain
        }
        State::Found(..) => {
            store::write_file(&plain, bytes)?;
            sealed
        }
        State::Empty | State::Unrecoverable => bail!("there is no usable identity"),
    };
    store::sync_dir(dir)?;
    if stale.exists() {
        protect::remove(&stale)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAME: &str = "vault.json";

    #[test]
    fn secrets_follow_the_protection_of_the_key() {
        let data =
            std::env::temp_dir().join(format!("mistl-sidecar-{:016x}", rand::random::<u64>()));
        let dir = data.join("identity");
        assert!(save_in(&dir, NAME, b"early").is_err(), "no identity yet");
        store::commit(&dir, &for_test(), None).unwrap();
        assert!(load_in(&dir, NAME).unwrap().is_empty());
        let one = |expected: &[u8]| {
            let found = load_in(&dir, NAME).unwrap();
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].as_slice(), expected);
        };
        let plain = || {
            std::fs::read_dir(&dir).unwrap().any(|entry| {
                let bytes = std::fs::read(entry.unwrap().path()).unwrap_or_default();
                bytes.windows(5).any(|part| part == b"dummy")
            })
        };
        save_in(&dir, NAME, b"dummy one").unwrap();
        one(b"dummy one");

        let handle = |cmd: &str, method: &str| {
            let args = json!({"confirm": true, "method": method});
            protect::handle(&dir, cmd, &args).unwrap()
        };
        assert_eq!(handle("key.protect", "test")["protected"], true);
        assert!(!plain(), "converted along with the key");
        one(b"dummy one");
        save_in(&dir, NAME, b"dummy two").unwrap();
        assert!(!plain());
        one(b"dummy two");

        // A locked key store: no answer rather than a wrong one.
        let bytes = std::fs::read(protect::sealed_path(&dir.join(NAME))).unwrap();
        handle("key.unprotect", "test");
        one(b"dummy two");
        assert!(plain());
        let sealed: seal::Sealed = serde_json::from_slice(&bytes).unwrap();
        seal::tests::break_store(&sealed);
        store::write_file(&protect::sealed_path(&dir.join(NAME)), &bytes).unwrap();
        assert!(load_in(&dir, NAME).is_err());
        std::fs::remove_dir_all(&data).unwrap();
    }
}
