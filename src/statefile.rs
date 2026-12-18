//! Shared read/write for the daemon's small `<data_dir>/*.json` runtime
//! state files.
//!
//! Several services persist a scrap of *runtime* state -- "was `ai provide`
//! running", "was the local API server running", "was the dashboard open"
//! -- so a restart (a rebuild, a self-update, a crash) can resume instead of
//! silently dropping back to off with no signal to the operator.
//!
//! Deliberately **not** `config.toml`: that file is the user-edited settings
//! surface (see [`crate::config`]), round-tripped verbatim on every
//! `config.set` and diffed/read by humans. "What was running last time" is
//! daemon-written runtime state, not a setting -- so this mirrors the
//! existing `<data_dir>/*.json` "table file" idiom already used by
//! `storage::folder_owner`'s `shared-folders.json` and `scheduler`'s
//! `scheduler-jobs.json`.
//!
//! The contract, shared by every caller:
//!
//! - A **missing** file is the expected "this has never run on this machine"
//!   state and reads as `T::default()`, not an error.
//! - An **empty** file reads as `T::default()` too (a torn write, or a file
//!   touched by hand).
//! - A **present but corrupt** file is surfaced as an `Err` instead of
//!   silently defaulting -- unlike a missing file, that means something
//!   wrote a bad file, which is worth a caller-visible `warn!` rather than
//!   quietly skipping resume with no trace of why.
//! - Writes are atomic (`<path>.tmp` then rename), the same idiom as
//!   `storage::folder_owner::write_table_file` /
//!   `scheduler::save_jobs_unlocked`.
//!
//! Callers keep their own one-field state struct and their own filename;
//! only this read/write pair is shared. Each caller's own tests cover that
//! it reads and writes *its* file; the contract above is tested once here.

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Reads a JSON file strictly, treating only a missing file as absent.
pub(crate) fn read_optional_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    read_optional_file(path)?
        .map(|bytes| {
            serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))
        })
        .transpose()
}

pub(crate) fn read_optional_file(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::metadata(path) {
        Ok(meta) if !meta.is_file() => anyhow::bail!("{} is not a regular file", path.display()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    }
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// Reads `<data_dir>/<file_name>`, falling back to `T::default()` for a
/// missing or empty file and erroring on a corrupt one. See the module doc
/// for why those three cases differ.
pub fn read<T: DeserializeOwned + Default>(data_dir: &Path, file_name: &str) -> Result<T> {
    let path = data_dir.join(file_name);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(T::default());
    }
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Atomically writes `state` to `<data_dir>/<file_name>`, creating the
/// directory if it does not exist yet.
pub fn write<T: Serialize>(data_dir: &Path, file_name: &str, state: &T) -> Result<()> {
    let path = data_dir.join(file_name);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let text =
        serde_json::to_string_pretty(state).with_context(|| format!("serializing {file_name}"))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
        .with_context(|| format!("renaming {} into {}", tmp.display(), path.display()))?;
    Ok(())
}

/// Creates `dir` (and parents). On Unix the directories are created with
/// mode 0700 so secrets stored beneath are not listable by other users;
/// Windows relies on the profile ACL. An already-existing directory is left
/// as it is.
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

/// Best-effort tightening of an existing secret file to 0600 on Unix (files
/// written by older versions used the umask default). No-op elsewhere.
pub fn restrict_existing(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Durable atomic replacement used for connection intent and daemon ownership.
/// Unix permissions are the umask defaults; use [`write_private`] for secrets.
pub fn write_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomic(path, bytes, false)
}

/// Like [`write_bytes`], but for secrets (signing keys, API keys, IPC
/// tokens): on Unix the parent directory is created 0700 and the file is
/// created 0600 (never briefly world-readable). Windows is unchanged.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomic(path, bytes, true)
}

fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> Result<()> {
    let parent = path.parent().context("missing state parent")?;
    if private {
        create_private_dir(parent)?;
    } else {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!("{:016x}.tmp", rand::random::<u64>()));
    let result = (|| -> Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        replace_path(&temp, path)?;
        #[cfg(unix)]
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// Move a staged file or directory into place on the same filesystem.
/// Callers flush the containing directory on Unix to make the move durable.
#[cfg(windows)]
pub(crate) fn replace_path(from: &Path, to: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    // Canonical paths include the extended-length prefix required by Win32.
    let from = std::fs::canonicalize(from)?;
    let to = std::fs::canonicalize(to.parent().context("missing state parent")?)?
        .join(to.file_name().context("missing state filename")?);
    let from: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: valid NUL-terminated strings, owned for the duration of the call.
    if unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
#[cfg(not(windows))]
pub(crate) fn replace_path(from: &Path, to: &Path) -> Result<()> {
    Ok(std::fs::rename(from, to)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use std::path::PathBuf;

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
    struct Flag {
        #[serde(default)]
        enabled: bool,
    }

    const FILE: &str = "statefile-test.json";

    fn scratch_dir(name: &str) -> PathBuf {
        let suffix: u64 = rand::random();
        let dir = std::env::temp_dir().join(format!("mistl-statefile-test-{name}-{suffix:016x}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_and_empty_files_read_as_the_default() {
        let dir = scratch_dir("default");
        assert_eq!(read::<Flag>(&dir, FILE).unwrap(), Flag::default());

        std::fs::write(dir.join(FILE), b"").unwrap();
        assert_eq!(read::<Flag>(&dir, FILE).unwrap(), Flag::default());
    }

    #[test]
    fn write_then_read_round_trips_and_a_later_write_clears_the_flag() {
        let dir = scratch_dir("roundtrip");
        write(&dir, FILE, &Flag { enabled: true }).unwrap();
        assert!(read::<Flag>(&dir, FILE).unwrap().enabled);

        write(&dir, FILE, &Flag { enabled: false }).unwrap();
        assert!(!read::<Flag>(&dir, FILE).unwrap().enabled);
    }

    #[test]
    fn a_corrupt_file_is_an_error_instead_of_silently_defaulting() {
        let dir = scratch_dir("corrupt");
        std::fs::write(dir.join(FILE), b"not json").unwrap();
        let err = read::<Flag>(&dir, FILE).unwrap_err();
        assert!(err.to_string().contains("parsing"), "{err}");
    }

    #[test]
    fn write_creates_missing_parent_directories() {
        let dir = scratch_dir("nested").join("nested").join("dirs");
        assert!(!dir.exists());
        write(&dir, FILE, &Flag { enabled: true }).unwrap();
        assert!(read::<Flag>(&dir, FILE).unwrap().enabled);
    }

    #[test]
    fn write_private_replaces_atomically_and_leaves_no_temp_files() {
        let dir = scratch_dir("private");
        let path = dir.join("secret.bin");
        write_private(&path, b"one").unwrap();
        write_private(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn write_private_uses_owner_only_modes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch_dir("private-mode").join("sub");
        let path = dir.join("secret.bin");
        write_private(&path, b"x").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&dir), 0o700);
    }
    #[cfg(windows)]
    #[test]
    fn private_atomic_replacement_supports_long_windows_paths() {
        let root = scratch_dir("long-path");
        let dir = root
            .join("a".repeat(80))
            .join("b".repeat(80))
            .join("c".repeat(80));
        let path = dir.join("encrypted.bin");
        assert!(path.as_os_str().len() > 260);
        write_private(&path, b"first encrypted generation").unwrap();
        write_private(&path, b"second encrypted generation").unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"second encrypted generation"
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }
}
