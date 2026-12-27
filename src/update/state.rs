//! A bounded snapshot of the files the next daemon may rewrite.

use std::collections::HashSet;
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::statefile;

const MAX_FILE: u64 = 8 * 1024 * 1024;
const MAX_TOTAL: u64 = 64 * 1024 * 1024;
const MANIFEST: &str = "manifest.json";
/// A plain key must not outlive `mistl key protect` in a snapshot, nor come
/// back from one. mistl saves and repairs these files itself.
const KEY_FILE: &str = "identity key";
/// Device permissions and revocations only move forward. An older copy brings
/// removed devices back and makes this daemon sign a second record under a
/// sequence number its peers already know.
const AUTH_STATE: &str = "device permissions and revocations";

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Root {
    Config,
    Data,
}

impl Root {
    fn name(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Data => "data",
        }
    }
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
struct Manifest {
    from: String,
    to: String,
    at: String,
    files: Vec<SavedFile>,
    skipped: Vec<Skipped>,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
struct SavedFile {
    root: Root,
    path: String,
    size: u64,
    sha256: String,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
struct Skipped {
    root: Root,
    path: String,
    reason: String,
}

#[derive(Serialize)]
pub(super) struct Summary {
    pub from: String,
    pub to: String,
    pub restored: usize,
    pub unchanged: usize,
    pub added_by_new: usize,
    /// Copy of the board posts that the snapshot replaced.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub newer_board_posts: Option<PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

impl Summary {
    pub fn log(&self) {
        info!(
            from = %self.from,
            to = %self.to,
            restored = self.restored,
            unchanged = self.unchanged,
            added_by_new = self.added_by_new,
            "update: state restore"
        );
        for error in &self.errors {
            warn!("update: {error}");
        }
    }
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn optional_metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn is_link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

fn require_dir(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("opening {}", path.display()))?;
    ensure!(
        meta.is_dir() && !is_link(&meta),
        "{} must be a regular directory",
        path.display()
    );
    Ok(())
}

struct Roots {
    config: PathBuf,
    data: PathBuf,
    bulk: Vec<PathBuf>,
}

impl Roots {
    fn new(config: &Path, data: &Path) -> Result<Self> {
        require_dir(config)?;
        require_dir(data)?;
        let config = config.canonicalize()?;
        let data = data.canonicalize()?;
        let custom_blocks = crate::config::Config::read_only(&config.join("config.toml"))
            .ok()
            .flatten()
            .and_then(|cfg| cfg.storage.blocks_dir);
        let bulk = [
            custom_blocks,
            std::env::var_os("MISTLM_CACHE_DIR").map(PathBuf::from),
        ]
        .into_iter()
        .flatten()
        .filter_map(|path| path.canonicalize().ok())
        .filter(|path| path != &config && path != &data)
        .collect();
        Ok(Self { config, data, bulk })
    }

    fn path(&self, root: Root) -> &Path {
        match root {
            Root::Config => &self.config,
            Root::Data => &self.data,
        }
    }

    fn walk(
        &self,
        mut visit: impl FnMut(Root, &Path, &Metadata, Option<&str>) -> Result<()>,
    ) -> Result<()> {
        // On Windows the config and data directories can be the same.
        if self.config != self.data {
            self.walk_dir(Root::Config, Path::new(""), &mut visit)?;
        }
        self.walk_dir(Root::Data, Path::new(""), &mut visit)
    }

    fn walk_dir(
        &self,
        root: Root,
        relative: &Path,
        visit: &mut impl FnMut(Root, &Path, &Metadata, Option<&str>) -> Result<()>,
    ) -> Result<()> {
        let dir = self.path(root).join(relative);
        let mut entries = fs::read_dir(&dir)
            .with_context(|| format!("listing {}", dir.display()))?
            .collect::<io::Result<Vec<_>>>()?;
        entries.sort_unstable_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = relative.join(entry.file_name());
            let absolute = entry.path();
            let meta = fs::symlink_metadata(&absolute)?;
            let reason = if is_link(&meta) {
                Some("symlink")
            } else if self.bulk.contains(&absolute) {
                Some("bulk data")
            } else {
                excluded(root, &path)
            };
            if meta.is_dir() && reason.is_none() {
                self.walk_dir(root, &path, visit)?;
            } else {
                visit(root, &path, &meta, reason)?;
            }
        }
        Ok(())
    }
}

/// Besides the updater's own files, those holding the root key or the vault
/// codes and [`AUTH_STATE`], bulk exclusions under data: `blocks/` (store), `escrow/blobs/`,
/// `vm/images/`, `vm/templates/`, and each VM's `disk.qcow2*` and
/// `ckpt/chunks/`. The walker also skips custom `storage.blocks_dir` and
/// `MISTLM_CACHE_DIR` inside either root. The default mistlm cache lives
/// outside the instance directories.
fn excluded(root: Root, path: &Path) -> Option<&'static str> {
    let name = path.file_name()?.to_string_lossy();
    if matches!(
        name.as_ref(),
        "daemon.lock" | "daemon.json" | "update-state.json" | "update-backup"
    ) || name.starts_with("daemon.log")
    {
        return Some("updater or daemon bookkeeping");
    }
    if root == Root::Data
        && path
            .strip_prefix("identity")
            .is_ok_and(crate::identity::is_key_file)
    {
        return Some(KEY_FILE);
    }
    if root == Root::Data
        && [
            "auth-state",
            "identity/grants.json",
            "identity/revocations.json",
        ]
        .iter()
        .any(|kept| path.starts_with(kept))
    {
        return Some(AUTH_STATE);
    }
    if root == Root::Data
        && (["blocks", "escrow/blobs", "vm/images", "vm/templates"]
            .iter()
            .any(|prefix| path.starts_with(prefix))
            || path.strip_prefix("vm").is_ok_and(|inside| {
                let mut parts = inside.components();
                parts.next();
                parts.as_path().starts_with("ckpt/chunks")
                    || (parts.as_path().components().count() == 1 && name.starts_with("disk.qcow2"))
            }))
    {
        return Some("bulk data");
    }
    None
}

/// The same on every platform: separated by `/`.
pub(crate) fn relative_name(path: &Path) -> String {
    path.iter()
        .map(|part| part.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn read_at_most(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(limit).read_to_end(&mut bytes))
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(bytes)
}

struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Called with the daemon lock held. Stage a directory next to `state`, then
/// publish the whole snapshot by atomically replacing its manifest. The
/// manifest's hash names the directory holding its files, so publication
/// also works on Windows, where a nonempty directory cannot replace another.
pub(super) fn snapshot(config: &Path, data: &Path, from: &str, to: &str) -> Result<String> {
    let roots = Roots::new(config, data)?;
    let backup = roots.data.join("update-backup");
    let state = backup.join("state");
    for dir in [&backup, &state] {
        statefile::create_private_dir(dir)?;
        require_dir(dir)?;
    }
    let stage = backup.join(".state-tmp");
    if optional_metadata(&stage)?.is_some() {
        fs::remove_dir_all(&stage)?;
    }
    statefile::create_private_dir(&stage)?;
    let stage = Staging(stage);
    let mut manifest = Manifest {
        from: from.into(),
        to: to.into(),
        at: chrono::Utc::now().to_rfc3339(),
        files: Vec::new(),
        skipped: Vec::new(),
    };
    let mut remaining = MAX_TOTAL;
    let mut capped = false;
    roots.walk(|root, path, meta, excluded| {
        let relative = relative_name(path);
        let reason = if let Some(reason) = excluded {
            reason
        } else if !meta.is_file() {
            "not a regular file"
        } else if path.to_str().is_none() {
            "path is not UTF-8"
        } else if capped {
            "64 MiB snapshot limit"
        } else if meta.len() > MAX_FILE {
            "8 MiB file limit"
        } else {
            let bytes = read_at_most(&roots.path(root).join(path), MAX_FILE + 1)?;
            let size = bytes.len() as u64;
            if size > MAX_FILE {
                "8 MiB file limit"
            } else if size > remaining {
                capped = true;
                "64 MiB snapshot limit"
            } else {
                statefile::write_private(&stage.0.join(root.name()).join(path), &bytes)?;
                remaining -= size;
                manifest.files.push(SavedFile {
                    root,
                    path: relative,
                    size,
                    sha256: hash(&bytes),
                });
                return Ok(());
            }
        };
        manifest.skipped.push(Skipped {
            root,
            path: relative,
            reason: reason.into(),
        });
        Ok(())
    })?;

    let bytes = serde_json::to_vec_pretty(&manifest)?;
    let generation = format!("files-{}", hash(&bytes));
    fs::rename(&stage.0, state.join(&generation))?;
    #[cfg(unix)]
    File::open(&state)?.sync_all()?;
    statefile::write_private(&state.join(MANIFEST), &bytes)?;
    for entry in fs::read_dir(&state).into_iter().flatten().flatten() {
        let name = entry.file_name();
        if name != generation.as_str()
            && name
                .to_str()
                .and_then(|name| name.strip_prefix("files-"))
                .is_some_and(|hash| {
                    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
            && let Err(error) = fs::remove_dir_all(entry.path())
        {
            warn!("update: could not remove old snapshot files: {error}");
        }
    }
    Ok(generation)
}

/// The `identity/` directories inside snapshots, also interrupted ones and
/// those whose removal failed. Links are not followed.
pub(crate) fn saved_identity_dirs(data: &Path) -> Result<Vec<PathBuf>> {
    let is_dir = |path: &Path| -> Result<bool> {
        let meta =
            optional_metadata(path).with_context(|| format!("checking {}", path.display()))?;
        Ok(meta.is_some_and(|meta| meta.is_dir() && !is_link(&meta)))
    };
    let backup = data.join("update-backup");
    let state = backup.join("state");
    let mut snapshots = vec![backup.join(".state-tmp")];
    if is_dir(&backup)? && is_dir(&state)? {
        for entry in fs::read_dir(&state).with_context(|| format!("listing {}", state.display()))? {
            snapshots.push(entry?.path());
        }
    }
    let mut found = Vec::new();
    for snapshot in snapshots {
        let saved = snapshot.join(Root::Data.name());
        let identity = saved.join("identity");
        if is_dir(&snapshot)? && is_dir(&saved)? && is_dir(&identity)? {
            found.push(identity);
        }
    }
    found.sort();
    Ok(found)
}

/// Check that a manifest path stays below its root and has no linked parents.
fn checked_path(root: &Path, relative: &str) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        let mut components = Path::new(part).components();
        ensure!(
            matches!(components.next(), Some(Component::Normal(name)) if name == part)
                && components.next().is_none(),
            "invalid snapshot path {relative:?}"
        );
        path.push(part);
        if let Some(meta) = optional_metadata(&path)? {
            ensure!(
                !is_link(&meta)
                    && if parts.peek().is_some() {
                        meta.is_dir()
                    } else {
                        meta.is_file()
                    },
                "cannot restore through {}",
                path.display()
            );
        }
    }
    Ok(path)
}

fn restore_file(file: &SavedFile, roots: &Roots, saved: &Path) -> Result<bool> {
    ensure!(file.size <= MAX_FILE, "invalid snapshot file size");
    let relative = Path::new(&file.path);
    ensure!(
        excluded(file.root, relative).is_none(),
        "excluded snapshot path"
    );
    let source_root = saved.join(file.root.name());
    require_dir(&source_root)?;
    let source = checked_path(&source_root, &file.path)?;
    let destination = checked_path(roots.path(file.root), &file.path)?;
    let bytes = read_at_most(&source, file.size + 1)?;
    ensure!(
        bytes.len() as u64 == file.size && hash(&bytes) == file.sha256,
        "snapshot checksum mismatch"
    );
    if optional_metadata(&destination)?.is_some()
        && read_at_most(&destination, file.size + 1)? == bytes
    {
        return Ok(false);
    }
    // The saved copies are owner-only, as are their replacements.
    statefile::write_private(&destination, &bytes)?;
    Ok(true)
}

/// Unlike the other files, the board's posts cannot be made again: keep those
/// written since the snapshot. Runs after the other files are back, and leaves
/// the posts as they are unless the copy and the new log are saved.
fn restore_posts(
    file: &SavedFile,
    roots: &Roots,
    saved: &Path,
    newer: &mut Option<PathBuf>,
) -> Result<bool> {
    let source = checked_path(&saved.join(file.root.name()), &file.path)?;
    checked_path(roots.path(file.root), &file.path)?;
    let older = read_at_most(&source, file.size + 1)?;
    *newer = crate::board::rollback::before_restore(&roots.data, &older)?;
    restore_file(file, roots, saved)
}

/// Restore the latest snapshot, or the exact generation made by this watcher.
/// The caller keeps the daemon lock held until the restore is done.
pub(super) fn restore(config: &Path, data: &Path, expected: Option<&str>) -> Result<Summary> {
    let roots = Roots::new(config, data)?;
    let backup = roots.data.join("update-backup");
    let state = backup.join("state");
    require_dir(&backup)?;
    require_dir(&state)?;
    let bytes = fs::read(state.join(MANIFEST)).context("reading the state snapshot manifest")?;
    let generation = format!("files-{}", hash(&bytes));
    ensure!(
        expected.is_none_or(|expected| expected == generation),
        "the state snapshot has been replaced"
    );
    let manifest: Manifest =
        serde_json::from_slice(&bytes).context("parsing the state snapshot manifest")?;
    let saved = state.join(generation);
    require_dir(&saved)?;
    let known: HashSet<_> = manifest
        .files
        .iter()
        .map(|entry| (entry.root, entry.path.as_str()))
        .chain(
            manifest
                .skipped
                .iter()
                .map(|entry| (entry.root, entry.path.as_str())),
        )
        .collect();
    let mut summary = Summary {
        from: manifest.from,
        to: manifest.to,
        restored: 0,
        unchanged: 0,
        added_by_new: 0,
        newer_board_posts: None,
        errors: Vec::new(),
    };
    let mut newer_posts = None;
    let is_posts = |file: &&SavedFile| file.root == Root::Data && file.path == crate::board::POSTS;
    // Snapshots by earlier releases contain these files.
    let is_kept = |file: &&SavedFile| {
        matches!(
            excluded(file.root, Path::new(&file.path)),
            Some(KEY_FILE | AUTH_STATE)
        )
    };
    let others = manifest
        .files
        .iter()
        .filter(|file| !is_posts(file) && !is_kept(file));
    for file in others.chain(manifest.files.iter().filter(is_posts)) {
        let result = if is_posts(&file) {
            restore_posts(file, &roots, &saved, &mut newer_posts)
        } else {
            restore_file(file, &roots, &saved)
        };
        match result {
            Ok(true) => summary.restored += 1,
            Ok(false) => summary.unchanged += 1,
            Err(error) => summary.errors.push(format!(
                "restoring {}/{}: {error:#}",
                file.root.name(),
                file.path
            )),
        }
    }
    if let Some(copy) = &newer_posts {
        warn!(copy = %copy.display(), "update: kept the newer board posts; `mistl board import` adds them again");
    }
    summary.newer_board_posts = newer_posts;
    if let Err(error) = roots.walk(|root, path, meta, reason| {
        if reason.is_none() && meta.is_file() {
            let relative = relative_name(path);
            if !known.contains(&(root, relative.as_str())) {
                info!("update: leaving added file {}/{relative}", root.name());
                summary.added_by_new += 1;
            }
        }
        Ok(())
    }) {
        summary
            .errors
            .push(format!("listing added files: {error:#}"));
    }
    // The snapshot may be from before the key was protected, or unprotected.
    if let Err(error) = super::state_format::settle(&roots.data) {
        summary
            .errors
            .push(format!("recording the state format: {error:#}"));
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dirs {
        _base: Staging,
        config: PathBuf,
        data: PathBuf,
    }

    impl Dirs {
        fn new() -> Self {
            let base = Staging(
                std::env::temp_dir()
                    .join(format!("mistl-update-state-{:016x}", rand::random::<u64>())),
            );
            let config = base.0.join("config");
            let data = base.0.join("data");
            fs::create_dir_all(&config).unwrap();
            fs::create_dir(&data).unwrap();
            Self {
                _base: base,
                config,
                data,
            }
        }

        fn manifest(&self) -> (PathBuf, Manifest) {
            let path = self.data.join("update-backup/state/manifest.json");
            let manifest = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            (path, manifest)
        }
    }

    #[test]
    fn snapshot_excludes_bulk_and_bookkeeping_and_stops_at_the_caps() {
        let dirs = Dirs::new();
        fs::write(dirs.config.join("config.toml"), "[stream]").unwrap();
        for path in [
            "daemon.log",
            "daemon.log.1",
            "daemon.lock",
            "daemon.json",
            "update-state.json",
            "update-backup/previous",
            "blocks/blob",
            "escrow/blobs/blob",
            "vm/images/base.img",
            "vm/templates/image",
            "vm/guest/disk.qcow2",
            "vm/guest/ckpt/chunks/chunk",
        ] {
            let path = dirs.data.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"skip").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(dirs.config.join("config.toml"), dirs.data.join("link.json"))
            .unwrap();
        File::create(dirs.data.join("00-big"))
            .unwrap()
            .set_len(MAX_FILE + 1)
            .unwrap();
        for number in 1..=8 {
            File::create(dirs.data.join(format!("{number:02}-large")))
                .unwrap()
                .set_len(MAX_FILE)
                .unwrap();
        }
        fs::write(dirs.data.join("vm/guest/vm.json"), "{}").unwrap();
        let generation = snapshot(&dirs.config, &dirs.data, "1.0.0", "2.0.0").unwrap();
        let (path, manifest) = dirs.manifest();
        let saved = path.parent().unwrap().join(generation);
        assert_eq!(manifest.files.len(), 8);
        assert_eq!(manifest.files[0].path, "config.toml");
        assert_eq!(manifest.files[0].sha256, hash(b"[stream]"));
        assert!(saved.join("data/07-large").is_file());
        let reason = |path: &str| {
            manifest
                .skipped
                .iter()
                .find(|entry| entry.path == path)
                .unwrap()
                .reason
                .as_str()
        };
        assert_eq!(reason("00-big"), "8 MiB file limit");
        assert_eq!(reason("08-large"), "64 MiB snapshot limit");
        assert_eq!(reason("vm/guest/vm.json"), "64 MiB snapshot limit");
        assert_eq!(reason("daemon.log.1"), "updater or daemon bookkeeping");
        assert_eq!(reason("update-backup"), "updater or daemon bookkeeping");
        assert_eq!(reason("blocks"), "bulk data");
        assert_eq!(reason("vm/guest/disk.qcow2"), "bulk data");
        #[cfg(unix)]
        assert_eq!(reason("link.json"), "symlink");
        let round_trip =
            serde_json::from_slice::<Manifest>(&serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert_eq!(round_trip, manifest);
    }

    #[test]
    fn restore_recreates_missing_files_leaves_added_files_and_can_be_repeated() {
        let dirs = Dirs::new();
        let config = dirs.config.join("config.toml");
        let lost = dirs.data.join("vm/guest/vm.json");
        let intact = dirs.data.join("unmodified");
        let added = dirs.data.join("new.json");
        fs::write(&config, "[stream]").unwrap();
        fs::create_dir_all(lost.parent().unwrap()).unwrap();
        fs::write(&lost, "{}").unwrap();
        fs::write(&intact, "same").unwrap();
        snapshot(&dirs.config, &dirs.data, "1", "2").unwrap();
        fs::write(&config, "converted").unwrap();
        fs::remove_dir_all(dirs.data.join("vm")).unwrap();
        fs::write(&added, "{}").unwrap();
        let summary = restore(&dirs.config, &dirs.data, None).unwrap();
        assert_eq!((&*summary.from, &*summary.to), ("1", "2"));
        assert_eq!(
            (summary.restored, summary.unchanged, summary.added_by_new),
            (2, 1, 1)
        );
        assert!(summary.errors.is_empty());
        assert_eq!(fs::read(&config).unwrap(), b"[stream]");
        assert_eq!(fs::read(&lost).unwrap(), b"{}");
        assert_eq!(fs::read(&added).unwrap(), b"{}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&lost).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let summary = restore(&dirs.config, &dirs.data, None).unwrap();
        assert_eq!(
            (summary.restored, summary.unchanged, summary.added_by_new),
            (0, 3, 1)
        );
        assert!(summary.errors.is_empty());
    }

    #[test]
    fn keys_and_device_permissions_neither_enter_a_snapshot_nor_come_back_from_an_older_one() {
        let dirs = Dirs::new();
        let identity = dirs.data.join("identity");
        let permissions = [
            "grants.json",
            "revocations.json",
            "../auth-state/records.json",
            "../auth-state/later/file",
        ];
        let keys = [
            "identity.json",
            "key.pkcs8.b64",
            "meta.json",
            "vault.json",
            "vault.0011.json.sealed",
            "key.pkcs8.0123.tmp",
            "backup/20260101T000000Z/key.pkcs8.b64",
            "preserved/0011/identity.json",
        ];
        let put = |text: &str| {
            for key in keys.iter().chain(&permissions) {
                statefile::write_private(&identity.join(key), text.as_bytes()).unwrap();
            }
        };
        fs::create_dir(&identity).unwrap();
        put("dummy secret");
        fs::write(identity.join("profile.json"), "{}").unwrap();
        let generation = snapshot(&dirs.config, &dirs.data, "1", "2").unwrap();
        let (path, mut manifest) = dirs.manifest();
        let state = path.parent().unwrap();
        let names: Vec<_> = manifest.files.iter().map(|file| &*file.path).collect();
        assert_eq!(names, ["identity/profile.json"]);
        let skipped = |reason| {
            let entries = manifest.skipped.iter();
            entries.filter(|entry| entry.reason == reason).count()
        };
        assert_eq!(skipped(KEY_FILE), keys.len());
        // `auth-state` is skipped as a whole.
        assert_eq!(skipped(AUTH_STATE), 3);

        // The same snapshot as an earlier release makes it.
        let saved = state.join(generation).join("data/identity");
        for key in keys.iter().chain(&permissions) {
            statefile::write_private(&saved.join(key), b"dummy secret").unwrap();
            let path = format!("identity/{key}").replace("identity/../", "");
            manifest.files.push(SavedFile {
                root: Root::Data,
                path,
                size: 12,
                sha256: hash(b"dummy secret"),
            });
        }
        let bytes = serde_json::to_vec(&manifest).unwrap();
        let older = format!("files-{}", hash(&bytes));
        fs::rename(saved.ancestors().nth(2).unwrap(), state.join(&older)).unwrap();
        fs::write(&path, bytes).unwrap();
        assert_eq!(
            saved_identity_dirs(&dirs.data).unwrap(),
            [state.join(&older).join("data/identity")]
        );
        put("current");
        // By hand, and by the watcher of a failed update.
        for expected in [None, Some(older.as_str())] {
            fs::write(identity.join("profile.json"), "changed").unwrap();
            let summary = restore(&dirs.config, &dirs.data, expected).unwrap();
            assert!(summary.errors.is_empty(), "{:?}", summary.errors);
            assert_eq!((summary.restored, summary.added_by_new), (1, 0));
            for key in keys.iter().chain(&permissions) {
                assert_eq!(fs::read(identity.join(key)).unwrap(), b"current");
            }
        }
        // Nor do they come back when they are gone.
        fs::remove_dir_all(dirs.data.join("auth-state")).unwrap();
        restore(&dirs.config, &dirs.data, None).unwrap();
        assert!(!dirs.data.join("auth-state").exists());
    }

    #[test]
    fn restore_records_the_format_of_the_key_and_not_of_the_snapshot() {
        let dirs = Dirs::new();
        let marker = dirs.data.join("state-format.json");
        let format = || {
            let bytes = fs::read(&marker).unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["format"].clone()
        };
        // Saved while the key was protected; it is plain by now.
        super::super::state_format::require_protected_key(&dirs.data).unwrap();
        snapshot(&dirs.config, &dirs.data, "1", "2").unwrap();
        super::super::state_format::settle(&dirs.data).unwrap();
        assert_eq!(format(), 1);
        let summary = restore(&dirs.config, &dirs.data, None).unwrap();
        assert!(summary.errors.is_empty(), "{:?}", summary.errors);
        // The file did come back, and was corrected.
        assert_eq!(summary.restored, 1);
        assert_eq!(format(), 1);
    }

    #[test]
    fn a_new_snapshot_replaces_the_old_generation() {
        let dirs = Dirs::new();
        let first = snapshot(&dirs.config, &dirs.data, "1", "2").unwrap();
        let second = snapshot(&dirs.config, &dirs.data, "2", "3").unwrap();
        let (path, manifest) = dirs.manifest();
        assert_eq!((&*manifest.from, &*manifest.to), ("2", "3"));
        let parent = path.parent().unwrap();
        assert!(!parent.join(&first).exists());
        assert!(parent.join(&second).is_dir());
        assert!(restore(&dirs.config, &dirs.data, Some(&first)).is_err());
        assert!(restore(&dirs.config, &dirs.data, Some(&second)).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn restore_does_not_follow_a_replacement_symlink() {
        let dirs = Dirs::new();
        let parent = dirs.data.join("subdir");
        fs::create_dir(&parent).unwrap();
        fs::write(parent.join("state"), "saved state").unwrap();
        snapshot(&dirs.config, &dirs.data, "1", "2").unwrap();
        fs::remove_dir_all(&parent).unwrap();
        let outside = dirs.data.parent().unwrap().join("outside");
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, parent).unwrap();
        let summary = restore(&dirs.config, &dirs.data, None).unwrap();
        assert_eq!(summary.restored, 0);
        assert_eq!(summary.errors.len(), 1);
        assert!(!outside.join("state").exists());
    }

    #[test]
    fn restore_keeps_newer_board_posts_and_starts_a_new_log() {
        let dirs = Dirs::new();
        let posts = dirs.data.join(crate::board::POSTS);
        let log = || {
            let state = fs::read(dirs.data.join("board-state.json")).unwrap();
            serde_json::from_slice::<serde_json::Value>(&state).unwrap()["log"].clone()
        };
        fs::write(&posts, "old\n").unwrap();
        snapshot(&dirs.config, &dirs.data, "1", "2").unwrap();
        let summary = restore(&dirs.config, &dirs.data, None).unwrap();
        assert_eq!(summary.newer_board_posts, None);
        fs::write(&posts, "old\nnew\n").unwrap();
        let summary = restore(&dirs.config, &dirs.data, None).unwrap();
        assert!(summary.errors.is_empty(), "{:?}", summary.errors);
        assert_eq!(fs::read(&posts).unwrap(), b"old\n");
        let copy = summary.newer_board_posts.unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"old\nnew\n");
        let first = log();
        assert!(first.is_string());
        // Nothing newer: neither another copy nor another log.
        let again = restore(&dirs.config, &dirs.data, None).unwrap();
        assert_eq!(again.newer_board_posts, None);
        assert_eq!(log(), first);
    }

    #[test]
    fn restore_leaves_board_posts_alone_if_no_new_log_can_be_started() {
        let dirs = Dirs::new();
        let posts = dirs.data.join(crate::board::POSTS);
        fs::write(&posts, "old\n").unwrap();
        snapshot(&dirs.config, &dirs.data, "1", "2").unwrap();
        fs::write(&posts, "old\nnew\n").unwrap();
        fs::write(dirs.data.join("board-state.json"), "damaged").unwrap();
        let summary = restore(&dirs.config, &dirs.data, None).unwrap();
        assert_eq!(summary.errors.len(), 1, "{:?}", summary.errors);
        assert_eq!(fs::read(&posts).unwrap(), b"old\nnew\n");
    }
}
