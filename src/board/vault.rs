//! Long-term copy of the board in the user's personal distributed vault
//! ([`crate::escrow`]), from which any daemon with the vault's code restores it.
//!
//! The app's main slot is an index of all channels and logs. The signed posts
//! are in further slots, [`SEGMENT`] of one log each, so that a new post
//! rewrites only the last one. Both only ever grow, which makes merging the
//! copies of several daemons simple.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

use super::post::{Post, check_name};
use super::store::{Heads, Holding};
use super::{Service, now_ms};
use crate::daemon::AppState;
use crate::escrow::vault::{self, Content, Keys, Master, Vault};

const FILE: &str = "board-vault.json";
const APP: &str = "mistl-board";
const INDEX_SCHEMA: &str = "mistl-board/index/1";
const SEGMENT_SCHEMA: &str = "mistl-board/segment/1";
/// Posts per slot. Even the largest posts fit into the default blob limit.
pub(super) const SEGMENT: u64 = 256;
/// Collects posts written shortly after each other.
const SAVE_DELAY: Duration = Duration::from_secs(15);
const CHECK_EVERY: Duration = Duration::from_secs(60);
/// Daemons that wrote at the same time must not do so again.
const JITTER_MS: u64 = 20_000;

#[derive(Clone, Default, Deserialize, Serialize)]
struct Saved {
    enabled: bool,
    /// Secret: whoever has it can read and change the whole vault.
    code: String,
    room: String,
    /// The vault's index was found, or is known not to exist yet.
    #[serde(default)]
    established: bool,
}

#[derive(Default, Deserialize, Serialize)]
struct Index {
    channels: BTreeMap<String, Holding>,
}

#[derive(Deserialize, Serialize)]
struct Segment<P> {
    posts: Vec<P>,
}

/// Outcome of the last sync.
#[derive(Clone, Default, Debug, PartialEq, Serialize)]
pub(super) struct Report {
    /// Posts here that the vault has too.
    pub saved: u64,
    /// Posts here that it lacks.
    pub unsaved: u64,
    /// Posts of the vault that could not be read yet.
    pub unavailable: u64,
    pub restored: usize,
    /// Channels left out because they belong to different networks here and
    /// in the vault.
    pub conflicts: Vec<String>,
    /// Why posts are unsaved.
    pub problem: Option<String>,
}

#[derive(Default)]
struct Status {
    report: Option<Report>,
    error: Option<String>,
    checked_ms: Option<u64>,
    copies: Option<(u64, u64)>,
}

/// What this daemon saw in the slots, valid for the code it was derived from.
pub(super) struct Session {
    master: Arc<Master>,
    code: String,
    /// Slot to its version and the number of posts in it.
    seen: HashMap<String, (String, u64)>,
}

impl Session {
    pub async fn new(code: String) -> Result<Self> {
        let secret = code.clone();
        let master = tokio::task::spawn_blocking(move || Master::derive(APP, &secret)).await?;
        Ok(Self {
            master: Arc::new(master),
            code,
            seen: HashMap::new(),
        })
    }

    fn segment(&self, channel: &str, log: &str, number: u64) -> Keys {
        let digest = Sha256::digest(format!("{channel}\n{log}"));
        self.master
            .part(&format!("log:{}:{number}", hex::encode(&digest[..16])))
    }
}

pub(super) struct Archive {
    dir: PathBuf,
    /// Held during a sync, so that only one runs.
    session: tokio::sync::Mutex<Option<Session>>,
    settings: tokio::sync::Mutex<()>,
    status: std::sync::Mutex<Status>,
    wake: Notify,
    started: AtomicBool,
}

impl Archive {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            session: Default::default(),
            settings: Default::default(),
            status: Default::default(),
            wake: Notify::new(),
            started: AtomicBool::new(false),
        }
    }

    fn load(&self) -> Result<Saved> {
        crate::statefile::restrict_existing(&self.dir.join(FILE));
        crate::statefile::read(&self.dir, FILE)
    }

    fn save(&self, saved: &Saved) -> Result<()> {
        crate::statefile::write_private(&self.dir.join(FILE), &serde_json::to_vec_pretty(saved)?)
    }
}

/// Keep the vault up to date if one is set up.
pub(crate) fn spawn_background(state: Arc<AppState>) {
    tokio::spawn(async move {
        let result = async {
            let saved: Saved = crate::statefile::read(&crate::config::data_dir()?, FILE)?;
            if saved.enabled {
                start(&super::service(&state).await?, &state);
            }
            anyhow::Ok(())
        };
        if let Err(error) = result.await {
            tracing::warn!(%error, "board vault: failed to start");
        }
    });
}

fn start(service: &Arc<Service>, state: &Arc<AppState>) {
    if !state.network.permitted() || service.archive.started.swap(true, Ordering::SeqCst) {
        return;
    }
    let (service, state) = (service.clone(), state.clone());
    tokio::spawn(async move {
        let mut changes = service.changes();
        loop {
            if let Err(error) = sync(&service, &state, false).await {
                tracing::debug!(%error, "board vault: sync failed");
            }
            let jitter = Duration::from_millis(rand::random::<u64>() % JITTER_MS);
            tokio::select! {
                _ = tokio::time::sleep(CHECK_EVERY + jitter) => {}
                _ = service.archive.wake.notified() => {}
                changed = changes.changed() => {
                    if changed.is_err() { break }
                    tokio::time::sleep(SAVE_DELAY).await;
                    changes.borrow_and_update();
                }
            }
        }
    });
}

/// Restore what is missing here and save what is missing in the vault.
/// `rebuild` starts a new index where none can be found or read.
async fn sync(service: &Service, state: &Arc<AppState>, rebuild: bool) -> Result<Option<Report>> {
    let archive = &service.archive;
    let mut session = archive.session.lock().await;
    let saved = archive.load()?;
    if !saved.enabled {
        return Ok(None);
    }
    let result = async {
        state.network.require_online()?;
        let slots = Vault::open(state, &saved.room).await?;
        if session.as_ref().is_none_or(|s| s.code != saved.code) {
            *session = Some(Session::new(saved.code.clone()).await?);
        }
        let session = session.as_mut().expect("session just set");
        let mut established = saved.established || rebuild;
        let result = exchange(service, &slots, session, &mut established, rebuild).await;
        if established && !saved.established {
            // `on` and `off` may have changed the rest meanwhile.
            let _settings = archive.settings.lock().await;
            let mut now = archive.load()?;
            if now.code == saved.code {
                now.established = true;
                archive.save(&now)?;
            }
        }
        let mut used: Vec<String> = session.seen.keys().cloned().collect();
        used.push(session.master.main().slot);
        Ok((result?, slots.copies(&used)))
    }
    .await;
    let mut status = archive.status.lock().expect("vault status");
    status.checked_ms = Some(now_ms());
    match result {
        Ok((report, copies)) => {
            status.copies = copies;
            status.error = None;
            status.report = Some(report.clone());
            Ok(Some(report))
        }
        Err(error) => {
            status.error = Some(format!("{error:#}"));
            Err(error)
        }
    }
}

pub(super) async fn exchange(
    service: &Service,
    slots: &Vault,
    session: &mut Session,
    established: &mut bool,
    rebuild: bool,
) -> Result<Report> {
    let mut report = Report::default();
    let main = session.master.main();
    let found = slots.get(&main).await?;
    check_schema(found.schema(), INDEX_SCHEMA)?;
    let index: Index = match &found.content {
        Content::Data(data) => {
            *established = true;
            serde_json::from_slice(data).context("reading the vault's index")?
        }
        Content::Absent => Index::default(),
        Content::Unreadable if rebuild => Index::default(),
        Content::Unreadable => bail!(
            "no reachable provider has the vault's index. If it is lost, \
             `mistl board vault sync --rebuild` replaces it with the posts of this daemon"
        ),
    };
    restore(service, slots, session, &index, &mut report).await?;

    let local = service.with(|board| board.holdings()).await?;
    let total = |heads: &Heads| heads.values().sum::<u64>();
    report.unsaved = local.values().map(|held| total(&held.heads)).sum();
    let providers = match slots.ready() {
        Ok(providers) => providers,
        Err(error) => {
            report.problem = Some(format!("{error:#}"));
            return Ok(report);
        }
    };
    // Starting an index next to one that is only out of reach would replace it.
    if !*established {
        if providers == 0 {
            report.problem = Some(
                "waiting for another provider of the vault, which may hold an earlier copy. \
                 If there is none, run `mistl board vault sync --rebuild`"
                    .into(),
            );
            return Ok(report);
        }
        *established = true;
    }

    let mut next = index.channels.clone();
    for (channel, mine) in &local {
        let theirs = index.channels.get(channel).cloned().unwrap_or_default();
        if !mine.joins(&theirs) {
            if !report.conflicts.contains(channel) {
                report.conflicts.push(channel.clone());
            }
            continue;
        }
        let mut heads = theirs.heads.clone();
        for (log, &n) in &mine.heads {
            let claimed = theirs.heads.get(log).copied().unwrap_or(0);
            let held = save_log(service, slots, session, channel, log, n, claimed).await;
            let held = held.unwrap_or_else(|(held, error)| {
                report.problem.get_or_insert_with(|| format!("{error:#}"));
                held
            });
            report.saved += held;
            if held > claimed {
                heads.insert(log.clone(), held);
            }
        }
        if !heads.is_empty() {
            let net = mine.net.clone().or(theirs.net);
            next.insert(channel.clone(), Holding { net, heads });
        }
    }
    report.unsaved = report.unsaved.saturating_sub(report.saved);

    // Last, so that the index never names posts that are not there.
    if next != index.channels
        || slots.conflict(&main)
        || (rebuild && matches!(found.content, Content::Unreadable))
    {
        let data = serde_json::to_vec(&Index { channels: next })?;
        slots.put(&main, &found, INDEX_SCHEMA, &data).await?;
    }
    Ok(report)
}

async fn restore(
    service: &Service,
    slots: &Vault,
    session: &mut Session,
    index: &Index,
    report: &mut Report,
) -> Result<()> {
    let local = service.with(|board| board.holdings()).await?;
    let mut posts = Vec::new();
    for (channel, theirs) in &index.channels {
        check_name("channel", channel)?;
        // Also finds channels that are bound here but still empty.
        let name = channel.clone();
        let mine = match local.get(channel) {
            Some(mine) => mine.clone(),
            None => service.with(move |board| board.holding(&name)).await?,
        };
        if !mine.joins(theirs) {
            report.conflicts.push(channel.clone());
            continue;
        }
        for (log, &n) in &theirs.heads {
            let mut have = mine.heads.get(log).copied().unwrap_or(0);
            while have < n {
                let number = have / SEGMENT;
                let first = number * SEGMENT + 1;
                let keys = session.segment(channel, log, number);
                let Some((version, found)) = read_segment(slots, &keys).await? else {
                    break;
                };
                session
                    .seen
                    .insert(keys.slot, (version, found.len() as u64));
                let (channel, log) = (channel.clone(), log.clone());
                let mut fresh = tokio::task::spawn_blocking(move || {
                    (first..)
                        .zip(&found)
                        .skip_while(|(at, _)| *at <= have)
                        .map_while(|(at, value)| {
                            Post::verify(value).ok().filter(|post| {
                                post.n == at && post.channel == channel && post.log_key() == log
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .await?;
                let Some(last) = fresh.last() else {
                    break;
                };
                have = last.n;
                posts.append(&mut fresh);
                if have % SEGMENT != 0 {
                    break;
                }
            }
            report.unavailable += n.saturating_sub(have);
        }
    }
    let channels = index.channels.clone();
    report.restored = service
        .with(move |board| board.restore(&channels, posts))
        .await??;
    if report.restored > 0 {
        tracing::info!(posts = report.restored, "board vault: restored");
        service.notify();
    }
    Ok(())
}

/// Version and posts of a segment, if it exists and can be read.
async fn read_segment(slots: &Vault, keys: &Keys) -> Result<Option<(String, Vec<Value>)>> {
    let slot = slots.get(keys).await?;
    check_schema(slot.schema(), SEGMENT_SCHEMA)?;
    let (Content::Data(data), Some(version)) = (&slot.content, slot.version()) else {
        return Ok(None);
    };
    let segment: Segment<Value> =
        serde_json::from_slice(data).context("reading a part of the vault")?;
    Ok(Some((version, segment.posts)))
}

/// Make the vault hold the first `n` posts of a log. Returns how many it does,
/// also on failure. `claimed` is what its index promises.
async fn save_log(
    service: &Service,
    slots: &Vault,
    session: &mut Session,
    channel: &str,
    log: &str,
    n: u64,
    claimed: u64,
) -> Result<u64, (u64, anyhow::Error)> {
    for number in 0..n.div_ceil(SEGMENT) {
        let before = number * SEGMENT;
        save_segment(service, slots, session, channel, log, number, n, claimed)
            .await
            .map_err(|error| (before, error))?;
    }
    Ok(n)
}

#[allow(clippy::too_many_arguments)]
async fn save_segment(
    service: &Service,
    slots: &Vault,
    session: &mut Session,
    channel: &str,
    log: &str,
    number: u64,
    n: u64,
    claimed: u64,
) -> Result<()> {
    let before = number * SEGMENT;
    let to = n.min(before + SEGMENT);
    let want = to - before;
    let keys = session.segment(channel, log, number);
    let conflict = slots.conflict(&keys);
    let known = session.seen.get(&keys.slot);
    if !conflict
        && known.is_some_and(|(version, count)| {
            *count >= want && slots.version(&keys).as_ref() == Some(version)
        })
    {
        return Ok(());
    }
    let slot = slots.get(&keys).await?;
    check_schema(slot.schema(), SEGMENT_SCHEMA)?;
    let mut data = None;
    match &slot.content {
        Content::Data(found) => {
            let count = serde_json::from_slice::<Segment<serde::de::IgnoredAny>>(found)
                .context("reading a part of the vault")?
                .posts
                .len() as u64;
            if count >= want {
                let version = slot.version().context("missing version")?;
                session.seen.insert(keys.slot.clone(), (version, count));
                if !conflict {
                    return Ok(());
                }
                data = Some((found.clone(), count));
            }
        }
        Content::Unreadable => ensure!(
            claimed.min(before + SEGMENT) <= to,
            "a part of the vault with more posts than here is out of reach"
        ),
        Content::Absent => {}
    }
    let (data, count) = match data {
        Some(data) => data,
        None => {
            let (channel, log) = (channel.to_owned(), log.to_owned());
            let posts = service
                .with(move |board| board.section(&channel, &log, before + 1, to))
                .await?;
            ensure!(posts.len() as u64 == want, "posts are missing here");
            (serde_json::to_vec(&Segment { posts })?, want)
        }
    };
    let version = slots.put(&keys, &slot, SEGMENT_SCHEMA, &data).await?;
    session.seen.insert(keys.slot, (version, count));
    Ok(())
}

fn check_schema(found: Option<&str>, expected: &str) -> Result<()> {
    ensure!(
        found.is_none_or(|found| found == expected),
        "the vault holds a board of another mistl version; update mistl"
    );
    Ok(())
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Args {
    code: Option<String>,
    new: bool,
    room: Option<String>,
    rebuild: bool,
    forget: bool,
}

pub(super) async fn handle(
    cmd: &str,
    args: Value,
    service: &Arc<Service>,
    state: &Arc<AppState>,
) -> Result<Value> {
    // Not shown on failure: the arguments may hold the code.
    let args: Args =
        serde_json::from_value(args).map_err(|_| anyhow::anyhow!("invalid vault arguments"))?;
    let archive = &service.archive;
    match cmd {
        "board.vault.on" => {
            let _settings = archive.settings.lock().await;
            let cfg = state.config().escrow;
            let saved = choose(archive.load()?, &args).await?;
            vault::check_room(&cfg, &saved.room)?;
            archive.save(&saved)?;
            let restart = !cfg.enabled || !cfg.rooms.contains(&saved.room);
            if restart {
                state.set_escrow_room(&saved.room, true)?;
            } else {
                start(service, state);
                archive.wake.notify_one();
            }
            Ok(json!({
                "room": saved.room, "restarting": restart,
                "code": args.new.then_some(&saved.code),
            }))
        }
        "board.vault.off" => {
            let _settings = archive.settings.lock().await;
            let mut saved = archive.load()?;
            ensure!(!saved.code.is_empty(), "no vault is set up");
            saved.enabled = false;
            if args.forget {
                saved = Saved::default();
            }
            archive.save(&saved)?;
            *archive.status.lock().expect("vault status") = Status::default();
            Ok(json!({ "enabled": false, "forgotten": args.forget }))
        }
        "board.vault.code" => {
            let saved = archive.load()?;
            ensure!(!saved.code.is_empty(), "no vault is set up");
            Ok(json!({ "code": saved.code }))
        }
        "board.vault.sync" => {
            let report = sync(service, state, args.rebuild).await?;
            Ok(json!(report.context(
                "the vault is off (see `mistl board vault on --help`)"
            )?))
        }
        "board.vault.status" => {
            let saved = archive.load()?;
            let status = archive.status.lock().expect("vault status");
            Ok(json!({
                "enabled": saved.enabled,
                "room": Some(saved.room).filter(|room| !room.is_empty()),
                "checked_ms": status.checked_ms, "error": status.error,
                "last": status.report,
                "copies": status.copies.map(|(copies, _)| copies),
                "target": status.copies.map(|(_, target)| target),
            }))
        }
        _ => bail!("unknown command: {cmd}"),
    }
}

/// Settings after `on`. A code that is already set up is never replaced: it
/// may be the only way to the posts in its vault.
async fn choose(mut saved: Saved, args: &Args) -> Result<Saved> {
    let code = if args.new {
        Some(vault::generate_code())
    } else {
        args.code
            .as_deref()
            .map(|code| vault::parse_code(code).context("this is not a vault code (tcv1-…)"))
            .transpose()?
    };
    if let Some(code) = code.filter(|code| *code != saved.code) {
        ensure!(
            saved.code.is_empty(),
            "another vault is set up. Keep its code (`mistl board vault code`), then run \
             `mistl board vault off --forget`"
        );
        saved = Saved {
            code,
            established: args.new,
            ..Default::default()
        };
    }
    ensure!(
        !saved.code.is_empty(),
        "no vault is set up: use --new to create one or --code-stdin for an existing one"
    );
    if let Some(room) = args.room.as_ref().filter(|room| **room != saved.room) {
        // Another room has other providers, which may know an earlier copy.
        saved.established &= saved.room.is_empty();
        saved.room = room.clone();
    } else if saved.room.is_empty() {
        let code = saved.code.clone();
        saved.room = tokio::task::spawn_blocking(move || vault::auto_room(&code)).await?;
    }
    saved.enabled = true;
    Ok(saved)
}

#[cfg(test)]
mod tests;
