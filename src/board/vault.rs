//! Durable copies of channels in the distributed vault ([`crate::escrow`]).
//!
//! A channel shared with a private AgentNet network is kept by its members,
//! with keys that follow from the network's secret. Channels that were never
//! shared can be backed up with a code of the operator. Both work the same:
//! [`SEGMENT`] signed posts of one log per slot, and an index slot that names
//! the logs. Everything only ever grows, which makes merging simple.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::Service;
use super::post::{Post, check_name};
use super::store::{Heads, MAX_LOGS_PER_CHANNEL, Scope};
use crate::daemon::AppState;
use crate::escrow::vault::{self, Access, Content, Keys, Master, Vault};

const FILE: &str = "board-vault.json";
const APP: &str = "mistl-board";
const INDEX_SCHEMA: &str = "mistl-board/index/2";
const SEGMENT_SCHEMA: &str = "mistl-board/segment/1";
/// Posts per slot. Even the largest posts fit into the default blob limit.
pub(super) const SEGMENT: u64 = 256;
/// Collects posts written shortly after each other.
const SAVE_DELAY: Duration = Duration::from_secs(10);
const CHECK_EVERY: Duration = Duration::from_secs(60);
const RETRY_EVERY: Duration = Duration::from_secs(15);
/// Every daemon saves its own log. Others step in only if it does not, each
/// after a different time, so that they do not all write the same.
const PATIENCE: Duration = Duration::from_secs(180);
const JITTER: Duration = Duration::from_secs(120);

/// Where a scope's channels are kept.
pub(crate) struct Place {
    pub scope: Scope,
    pub room: String,
    /// All keys are derived from it.
    pub code: String,
    /// Nodes that may read and add copies; all that know the room if `None`.
    pub access: Option<Access>,
    /// Whether this daemon still has access itself.
    pub active: Box<dyn Fn() -> bool + Send + Sync>,
}

#[derive(Default, Deserialize, Serialize)]
struct Index {
    channels: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Deserialize, Serialize)]
struct Segment<P> {
    posts: Vec<P>,
}

/// State of one channel in the vault.
#[derive(Clone, Default, Debug, PartialEq, Serialize)]
pub(super) struct Report {
    /// Posts here that the vault has too.
    pub saved: u64,
    /// Posts here that it lacks so far.
    pub unsaved: u64,
    /// Copies of the least replicated part, and how many there should be.
    pub copies: Option<u64>,
    pub target: Option<u64>,
    pub problem: Option<String>,
    #[serde(skip)]
    slots: Vec<String>,
}

impl Report {
    fn fail(&mut self, error: anyhow::Error) {
        self.problem.get_or_insert_with(|| format!("{error:#}"));
    }
}

type Reports = BTreeMap<String, Report>;

#[derive(Clone, Default)]
struct Status {
    channels: Reports,
    error: Option<String>,
}

/// Keys of a place and what this daemon saw in its slots.
pub(super) struct Session {
    master: Master,
    /// Slot to its version and the number of posts in it.
    seen: HashMap<String, (String, u64)>,
    /// Slot that another daemon should write, and since when.
    waiting: HashMap<String, Instant>,
    patience: Duration,
}

impl Session {
    pub async fn new(code: String) -> Result<Self> {
        Ok(Self {
            master: tokio::task::spawn_blocking(move || Master::derive(APP, &code)).await?,
            seen: HashMap::new(),
            waiting: HashMap::new(),
            patience: PATIENCE + JITTER.mul_f64(rand::random()),
        })
    }

    fn index(&self, scope: &Scope, channel: &str) -> Keys {
        match scope {
            Scope::Own => self.master.main(),
            Scope::Net(_) => self
                .master
                .part(&format!("channel:{}", short_hash(channel))),
        }
    }

    fn segment(&self, channel: &str, log: &str, number: u64) -> Keys {
        let log = short_hash(&format!("{channel}\n{log}"));
        self.master.part(&format!("log:{log}:{number}"))
    }

    /// Whether `slot` has needed a write for at least `patience`.
    fn overdue(&mut self, slot: &str, patience: Duration) -> bool {
        let since = self.waiting.entry(slot.into()).or_insert_with(Instant::now);
        since.elapsed() >= patience
    }
}

fn short_hash(text: &str) -> String {
    hex::encode(&Sha256::digest(text)[..16])
}

/// Keep the channels of a place in its vault, and this board up to date with
/// it, until `stopped`.
pub(crate) async fn keep(
    service: Arc<Service>,
    state: Arc<AppState>,
    place: Place,
    stopped: CancellationToken,
) {
    let mut changes = service.changes();
    let mut open: Option<(Vault, Session)> = None;
    loop {
        let result = tokio::select! {
            _ = stopped.cancelled() => break,
            result = visit(&service, &state, &place, &mut open) => result,
        };
        let status = match result {
            Ok(channels) => Status {
                channels,
                error: None,
            },
            Err(error) => {
                tracing::debug!(%error, "board: vault sync failed");
                Status {
                    channels: service.archive.status(&place.scope).channels,
                    error: Some(format!("{error:#}")),
                }
            }
        };
        let done = status.error.is_none() && status.channels.values().all(|c| c.problem.is_none());
        service
            .archive
            .statuses()
            .insert(place.scope.clone(), status);
        let pause = if done { CHECK_EVERY } else { RETRY_EVERY };
        tokio::select! {
            _ = stopped.cancelled() => break,
            _ = tokio::time::sleep(pause.mul_f64(1.0 + rand::random::<f64>() / 4.0)) => {}
            _ = changes.changed() => {
                tokio::select! {
                    _ = stopped.cancelled() => break,
                    _ = tokio::time::sleep(SAVE_DELAY) => {}
                }
                changes.borrow_and_update();
            }
        }
    }
    if let Some((vault, _)) = open {
        vault.close().await;
    }
}

async fn visit(
    service: &Service,
    state: &Arc<AppState>,
    place: &Place,
    open: &mut Option<(Vault, Session)>,
) -> Result<Reports> {
    let scope = place.scope.clone();
    let channels = service.with(move |board| board.channels(&scope)).await?;
    let needed = place.scope == Scope::Own || !channels.is_empty();
    if !needed || !(place.active)() {
        if let Some((vault, _)) = open.take() {
            vault.close().await;
        }
        ensure!(!needed, "this daemon's membership has ended");
        return Ok(Reports::new());
    }
    if open.is_none() {
        let session = Session::new(place.code.clone()).await?;
        let vault = Vault::open(state, &place.room, place.access.clone()).await?;
        *open = Some((vault, session));
    }
    let (vault, session) = open.as_mut().expect("just opened");
    exchange(service, vault, session, &place.scope).await
}

/// Restore what is missing here and save what is missing in the vault.
pub(super) async fn exchange(
    service: &Service,
    slots: &Vault,
    session: &mut Session,
    scope: &Scope,
) -> Result<Reports> {
    let own = scope.clone();
    let channels = service.with(move |board| board.channels(&own)).await?;
    let mut reports = Reports::new();
    if *scope == Scope::Own {
        sync_index(service, slots, session, scope, channels, &mut reports).await?;
    } else {
        for (channel, heads) in channels {
            let one = BTreeMap::from([(channel.clone(), heads)]);
            let result = sync_index(service, slots, session, scope, one, &mut reports).await;
            if let Err(error) = result {
                reports.entry(channel).or_default().fail(error);
            }
        }
    }
    for report in reports.values_mut() {
        let copies = slots.copies(&report.slots);
        report.copies = copies.map(|(copies, _)| copies);
        report.target = copies.map(|(_, target)| target);
    }
    Ok(reports)
}

/// Sync the channels of one index. `local` are those known here.
async fn sync_index(
    service: &Service,
    slots: &Vault,
    session: &mut Session,
    scope: &Scope,
    local: BTreeMap<String, Heads>,
    reports: &mut Reports,
) -> Result<()> {
    let keys = session.index(scope, local.keys().next().map_or("", String::as_str));
    let found = slots.get(&keys).await?;
    check_schema(found.schema(), INDEX_SCHEMA)?;
    let mut index = Index::default();
    let mut lost = false;
    let mut unreadable = false;
    match &found.content {
        Content::Data(data) => {
            index = serde_json::from_slice(data).context("reading the vault's index")?;
        }
        Content::Absent => {}
        Content::Unreadable => {
            unreadable = true;
            lost = session.overdue(&keys.slot, slots.dead_after());
        }
    }
    // Only its operator adds channels to a backup.
    index.channels.retain(|channel, _| {
        check_name("channel", channel).is_ok()
            && (*scope == Scope::Own || local.contains_key(channel))
    });

    for channel in index.channels.keys().chain(local.keys()) {
        reports.entry(channel.clone()).or_default();
    }
    let mut posts = Vec::new();
    for (channel, logs) in &index.channels {
        let heads = local.get(channel);
        for log in logs.iter().take(MAX_LOGS_PER_CHANNEL) {
            let have = heads.and_then(|heads| heads.get(log)).copied();
            let result = read_log(slots, session, channel, log, have.unwrap_or(0), &mut posts);
            if let Err(error) = result.await {
                reports.entry(channel.clone()).or_default().fail(error);
            }
        }
    }
    let (own, posts_scope) = (scope.clone(), scope.clone());
    let restored = service
        .with(move |board| board.restore(&posts_scope, posts))
        .await??;
    if restored > 0 {
        tracing::info!(posts = restored, "board: restored from the vault");
        service.notify();
    }

    let (now, own_log) = service
        .with(move |board| (board.channels(&own), board.own_log()))
        .await?;
    let ready = slots.ready().map_err(|error| error.to_string());
    let mut next = index.channels.clone();
    let mut urgent = lost;
    for (channel, heads) in &now {
        // Shared or noticed only after this round began.
        let Some(report) = reports.get_mut(channel) else {
            continue;
        };
        for (log, &n) in heads {
            let log = LogSync {
                service,
                slots,
                channel,
                log,
                n,
                own: *log == own_log,
                write: ready.is_ok(),
            };
            let saved = log.save(session, report).await;
            report.saved += saved;
            report.unsaved += n - saved;
            if saved > 0
                && next
                    .entry(channel.clone())
                    .or_default()
                    .insert(log.log.into())
            {
                urgent |= log.own;
            }
        }
        if let Err(problem) = &ready {
            report.fail(anyhow!("{problem}"));
        } else if unreadable && !lost {
            report.fail(anyhow!("waiting for a provider that has the vault's index"));
        }
        report.slots.push(keys.slot.clone());
    }
    if ready.is_err() || (unreadable && !lost) {
        return Ok(());
    }
    next.retain(|_, logs| !logs.is_empty());
    if !lost && next == index.channels && !slots.conflict(&keys) {
        session.waiting.remove(&keys.slot);
        return Ok(());
    }
    // Last, so that the index never names logs that are not there.
    let patience = session.patience;
    if urgent || session.overdue(&keys.slot, patience) {
        let data = serde_json::to_vec(&Index { channels: next })?;
        slots.put(&keys, &found, INDEX_SCHEMA, &data).await?;
        session.waiting.remove(&keys.slot);
    }
    Ok(())
}

/// Append the posts of a log after `have` to `posts`.
async fn read_log(
    slots: &Vault,
    session: &mut Session,
    channel: &str,
    log: &str,
    mut have: u64,
    posts: &mut Vec<Post>,
) -> Result<()> {
    loop {
        let before = have / SEGMENT * SEGMENT;
        let keys = session.segment(channel, log, have / SEGMENT);
        let Some(version) = slots.version(&keys) else {
            return Ok(());
        };
        if let Some((known, count)) = session.seen.get(&keys.slot)
            && *known == version
            && before + count <= have
        {
            return Ok(());
        }
        let slot = slots.get(&keys).await?;
        check_schema(slot.schema(), SEGMENT_SCHEMA)?;
        let data = match (&slot.content, slot.version()) {
            (Content::Data(data), Some(version)) => {
                let segment: Segment<Value> =
                    serde_json::from_slice(data).context("reading a part of the vault")?;
                let count = segment.posts.len() as u64;
                session.seen.insert(keys.slot, (version, count));
                segment.posts
            }
            (Content::Unreadable, _) => {
                bail!("some posts are out of reach until another provider is online")
            }
            _ => return Ok(()),
        };
        let (channel, log) = (channel.to_owned(), log.to_owned());
        let mut fresh = tokio::task::spawn_blocking(move || {
            (before + 1..=before + SEGMENT)
                .zip(&data)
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
            return Ok(());
        };
        have = last.n;
        posts.append(&mut fresh);
        if !have.is_multiple_of(SEGMENT) {
            return Ok(());
        }
    }
}

struct LogSync<'a> {
    service: &'a Service,
    slots: &'a Vault,
    channel: &'a str,
    log: &'a str,
    /// Posts held here.
    n: u64,
    /// This daemon writes the log.
    own: bool,
    write: bool,
}

impl LogSync<'_> {
    /// Returns how many posts the vault has, from the first on.
    async fn save(&self, session: &mut Session, report: &mut Report) -> u64 {
        for number in 0..self.n.div_ceil(SEGMENT) {
            let keys = session.segment(self.channel, self.log, number);
            report.slots.push(keys.slot.clone());
            match self.segment(session, &keys, number).await {
                Ok(true) => {}
                Ok(false) => return number * SEGMENT,
                Err(error) => {
                    report.fail(error);
                    return number * SEGMENT;
                }
            }
        }
        self.n
    }

    /// Whether the vault has all posts of the segment that are held here.
    async fn segment(&self, session: &mut Session, keys: &Keys, number: u64) -> Result<bool> {
        let before = number * SEGMENT;
        let want = self.n.min(before + SEGMENT) - before;
        let conflict = self.slots.conflict(keys);
        let version = self.slots.version(keys);
        let known = match session.seen.get(&keys.slot) {
            Some((known, count)) => version.as_ref() == Some(known) && *count >= want,
            // Its author checks the parts that no longer change.
            None => !self.own && want == SEGMENT && version.is_some(),
        };
        if known && !conflict {
            session.waiting.remove(&keys.slot);
            return Ok(true);
        }
        if !self.write {
            return Ok(false);
        }
        let slot = self.slots.get(keys).await?;
        check_schema(slot.schema(), SEGMENT_SCHEMA)?;
        let mut patience = session.patience;
        let mut longer = None;
        match &slot.content {
            Content::Data(data) => {
                let segment: Segment<serde::de::IgnoredAny> =
                    serde_json::from_slice(data).context("reading a part of the vault")?;
                let count = segment.posts.len() as u64;
                let version = slot.version().context("missing version")?;
                session.seen.insert(keys.slot.clone(), (version, count));
                if count >= want {
                    if !conflict {
                        session.waiting.remove(&keys.slot);
                        return Ok(true);
                    }
                    longer = Some((data.clone(), count));
                }
            }
            // It may be longer than what is held here.
            Content::Unreadable => patience = self.slots.dead_after(),
            Content::Absent => {}
        }
        if !self.own && !session.overdue(&keys.slot, patience) {
            return Ok(longer.is_some());
        }
        let (data, count) = match longer {
            Some(longer) => longer,
            None => {
                let (channel, log) = (self.channel.to_owned(), self.log.to_owned());
                let posts = self
                    .service
                    .with(move |board| board.section(&channel, &log, before + 1, before + want))
                    .await?;
                ensure!(posts.len() as u64 == want, "posts are missing here");
                (serde_json::to_vec(&Segment { posts })?, want)
            }
        };
        let version = self.slots.put(keys, &slot, SEGMENT_SCHEMA, &data).await?;
        session.waiting.remove(&keys.slot);
        session.seen.insert(keys.slot.clone(), (version, count));
        Ok(true)
    }
}

fn check_schema(found: Option<&str>, expected: &str) -> Result<()> {
    ensure!(
        found.is_none_or(|found| found == expected),
        "the vault holds data of another mistl version"
    );
    Ok(())
}

/// Settings of the operator's backup.
#[derive(Clone, Default, Deserialize, Serialize)]
struct Saved {
    enabled: bool,
    /// Secret: whoever has it can read and change the backup.
    code: String,
    room: String,
}

pub(super) struct Archive {
    dir: PathBuf,
    statuses: Mutex<HashMap<Scope, Status>>,
    /// Stops the running backup.
    backup: tokio::sync::Mutex<Option<CancellationToken>>,
}

impl Archive {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            statuses: Default::default(),
            backup: Default::default(),
        }
    }

    fn statuses(&self) -> MutexGuard<'_, HashMap<Scope, Status>> {
        self.statuses.lock().expect("vault status")
    }

    fn status(&self, scope: &Scope) -> Status {
        self.statuses().get(scope).cloned().unwrap_or_default()
    }

    /// State of a channel shared with `net`.
    pub fn shared(&self, net: &str, channel: &str) -> Report {
        let status = self.status(&Scope::Net(net.into()));
        let mut report = status.channels.get(channel).cloned().unwrap_or_default();
        report.problem = status.error.or(report.problem);
        report
    }

    fn load(&self) -> Result<Saved> {
        crate::statefile::restrict_existing(&self.dir.join(FILE));
        crate::statefile::read(&self.dir, FILE)
    }

    fn save(&self, saved: &Saved) -> Result<()> {
        crate::statefile::write_private(&self.dir.join(FILE), &serde_json::to_vec_pretty(saved)?)
    }
}

/// Continue the backup if it is on.
pub(crate) fn spawn_background(state: Arc<AppState>) {
    tokio::spawn(async move {
        let result = async {
            let saved: Saved = crate::statefile::read(&crate::config::data_dir()?, FILE)?;
            if saved.enabled {
                let service = super::service(&state).await?;
                let mut running = service.archive.backup.lock().await;
                start(&service, &state, &mut running, service.archive.load()?);
            }
            anyhow::Ok(())
        };
        if let Err(error) = result.await {
            tracing::warn!(%error, "board: backup failed to start");
        }
    });
}

fn start(
    service: &Arc<Service>,
    state: &Arc<AppState>,
    running: &mut Option<CancellationToken>,
    saved: Saved,
) {
    if !saved.enabled || !state.network.permitted() || running.is_some() {
        return;
    }
    let place = Place {
        scope: Scope::Own,
        room: saved.room,
        code: saved.code,
        access: None,
        active: Box::new(|| true),
    };
    let stop = CancellationToken::new();
    *running = Some(stop.clone());
    tokio::spawn(keep(service.clone(), state.clone(), place, stop));
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Args {
    code: Option<String>,
    forget: bool,
}

pub(super) async fn handle(
    cmd: &str,
    args: Value,
    service: &Arc<Service>,
    state: &Arc<AppState>,
) -> Result<Value> {
    // Not shown on failure: the arguments may hold the code.
    let args: Args = serde_json::from_value(args).map_err(|_| anyhow!("invalid arguments"))?;
    let archive = &service.archive;
    match cmd {
        "board.backup.on" => {
            let mut running = archive.backup.lock().await;
            let saved = choose(archive.load()?, args.code.as_deref()).await?;
            archive.save(&saved)?;
            let answer = json!({ "room": saved.room, "code": saved.code });
            start(service, state, &mut running, saved);
            Ok(answer)
        }
        "board.backup.off" => {
            let mut running = archive.backup.lock().await;
            let mut saved = archive.load()?;
            ensure!(!saved.code.is_empty(), "no backup is set up");
            saved.enabled = false;
            if args.forget {
                saved = Saved::default();
            }
            archive.save(&saved)?;
            if let Some(stop) = running.take() {
                stop.cancel();
            }
            archive.statuses().remove(&Scope::Own);
            Ok(json!({ "enabled": false, "forgotten": args.forget }))
        }
        "board.backup.status" => {
            let saved = archive.load()?;
            let status = archive.status(&Scope::Own);
            Ok(json!({
                "enabled": saved.enabled,
                "room": Some(saved.room).filter(|room| !room.is_empty()),
                "channels": status.channels, "problem": status.error,
            }))
        }
        _ => bail!("unknown command: {cmd}"),
    }
}

/// Settings after `on`. A code that is already set up is never replaced: it
/// may be the only way to the posts saved with it.
async fn choose(mut saved: Saved, code: Option<&str>) -> Result<Saved> {
    let code = match code {
        Some(code) => vault::parse_code(code).context("this is not a vault code (tcv1-…)")?,
        None if saved.code.is_empty() => vault::generate_code(),
        None => saved.code.clone(),
    };
    if code != saved.code {
        ensure!(
            saved.code.is_empty(),
            "a backup with another code is set up. Keep that code (`mistl board backup on` shows \
             it), then run `mistl board backup off --forget`"
        );
        let secret = code.clone();
        saved.room = tokio::task::spawn_blocking(move || vault::auto_room(&secret)).await?;
        saved.code = code;
    }
    saved.enabled = true;
    Ok(saved)
}

#[cfg(test)]
mod tests;
