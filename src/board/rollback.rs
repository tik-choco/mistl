//! Going back to a version that cannot read posts with metadata, without
//! losing posts or using a position of a log twice.
//!
//! The posts file is never shortened in place: a full copy stays next to it,
//! and the daemon goes on in a new log. Continuing the old one would sign other
//! posts at positions that members or the full copy already have.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use super::now_ms;
use super::post::{Post, fresh_id};
use super::state::State;
use super::store::POSTS;

/// Name of a full copy: this, the time in ms, and `.jsonl`.
const COPY_PREFIX: &str = "board-posts.full-";

#[derive(Debug, PartialEq)]
pub(super) struct Downgraded {
    /// Full copy of the posts.
    pub copy: PathBuf,
    /// Posts that are only in the copy.
    pub hidden: usize,
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct Imported {
    pub added: usize,
    /// Posts that differ from the ones here at the same position, or follow
    /// such a post. They stay in the file only.
    pub conflicts: usize,
}

/// Complete lines of a posts file; a crash may leave a partial last one.
fn lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| line.ends_with(b"\n"))
}

fn position(post: &Post) -> (String, String) {
    (post.channel.clone(), post.log_key())
}

fn save_copy(dir: &Path, bytes: &[u8]) -> Result<PathBuf> {
    let mut at = now_ms();
    let path = loop {
        let path = dir.join(format!("{COPY_PREFIX}{at}.jsonl"));
        if !path.try_exists()? {
            break path;
        }
        at += 1;
    };
    crate::statefile::write_private(&path, bytes)?;
    Ok(path)
}

/// Leave only what versions without metadata can open: of each log, the posts
/// before its first one with metadata. `None` if they can open all of it.
/// The daemon must be stopped.
pub(super) fn downgrade(dir: &Path) -> Result<Option<Downgraded>> {
    let path = dir.join(POSTS);
    let Some(bytes) = crate::statefile::read_optional_file(&path)? else {
        return Ok(None);
    };
    let mut cut = HashSet::new();
    let mut kept = Vec::new();
    // Number of posts kept up to each old position.
    let mut moved = vec![0];
    let mut count = 0;
    for (index, line) in lines(&bytes).enumerate() {
        let post: Post = serde_json::from_slice(line)
            .with_context(|| format!("parsing {} line {}", path.display(), index + 1))?;
        if !post.meta.is_empty() {
            cut.insert(position(&post));
        }
        if !cut.contains(&position(&post)) {
            kept.extend_from_slice(line);
            count += 1;
        }
        moved.push(count);
    }
    if cut.is_empty() {
        return Ok(None);
    }
    let mut state = State::open(dir.to_path_buf())?;
    let copy = save_copy(dir, &bytes)?;
    // The new log comes first: it does no harm if the rest does not happen.
    state.keep_log(&fresh_id())?;
    crate::statefile::write_private(&path, &kept)?;
    state.renumber_read(|seq| {
        let last = moved.len() - 1;
        moved[usize::try_from(seq).map_or(last, |seq| seq.min(last))]
    })?;
    Ok(Some(Downgraded {
        copy,
        hidden: moved.len() - 1 - count as usize,
    }))
}

/// Add the posts of `file` that are missing here. All or nothing; the file
/// stays as it is. The daemon must be stopped.
pub(super) fn import(dir: &Path, file: &Path) -> Result<Imported> {
    let source = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let path = dir.join(POSTS);
    let current = crate::statefile::read_optional_file(&path)?.unwrap_or_default();
    let mut merged = Vec::new();
    let mut logs: HashMap<(String, String), Vec<String>> = HashMap::new();
    for (index, line) in lines(&current).enumerate() {
        let at = || format!("{} line {}", path.display(), index + 1);
        let post: Post =
            serde_json::from_slice(line).with_context(|| format!("parsing {}", at()))?;
        let log = logs.entry(position(&post)).or_default();
        ensure!(post.n == log.len() as u64 + 1, "{} is out of order", at());
        log.push(post.id()?);
        merged.extend_from_slice(line);
    }
    let mut result = Imported::default();
    let mut diverged = HashSet::new();
    let mut with_meta = BTreeSet::new();
    for (index, line) in lines(&source).enumerate() {
        let at = || format!("{} line {}", file.display(), index + 1);
        let value: Value =
            serde_json::from_slice(line).with_context(|| format!("parsing {}", at()))?;
        let post = Post::verify(&value).with_context(at)?;
        let key = position(&post);
        let id = post.id()?;
        let log = logs.entry(key.clone()).or_default();
        let index = usize::try_from(post.n).context("invalid post position")?;
        ensure!(
            (1..=log.len() + 1).contains(&index) || diverged.contains(&key),
            "{} is out of order",
            at()
        );
        if diverged.contains(&key) || log.get(index - 1).is_some_and(|known| *known != id) {
            diverged.insert(key);
            result.conflicts += 1;
        } else if index > log.len() {
            if !post.meta.is_empty() {
                with_meta.insert(post.channel.clone());
            }
            serde_json::to_writer(&mut merged, &post)?;
            merged.push(b'\n');
            log.push(id);
            result.added += 1;
        }
    }
    let state = State::open(dir.to_path_buf())?;
    for channel in with_meta {
        state.check_metadata(&channel)?;
    }
    if result.added > 0 {
        crate::statefile::write_private(&path, &merged)?;
    }
    Ok(result)
}

/// Before an update snapshot replaces the posts with `older`: copy the ones
/// here and start a new log, unless nothing changes. Returns the copy, if any.
pub(crate) fn before_restore(dir: &Path, older: &[u8]) -> Result<Option<PathBuf>> {
    let current = crate::statefile::read_optional_file(&dir.join(POSTS))?;
    if current.as_deref() == Some(older) {
        return Ok(None);
    }
    let mut state = State::open(dir.to_path_buf())?;
    let copy = current.map(|bytes| save_copy(dir, &bytes)).transpose()?;
    state.keep_log(&fresh_id())?;
    Ok(copy)
}

/// Run `change` on the data directory while no daemon can use it.
pub(super) fn offline<T>(change: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let dir = crate::config::data_dir()?;
    let wait = std::time::Duration::from_secs(1);
    let Some(_idle) = crate::runtime::lock_daemon_idle(&dir, wait)? else {
        bail!("the daemon is running; stop it first with `mistl daemon stop`");
    };
    change(&dir)
}
