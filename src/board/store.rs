//! The append-only post log and everything derived from it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::now_ms;
use super::post::{Entry, Kind, MAX_POST_BYTES, Meta, Post, check_name, fresh_id, parse_expiry};
use super::state::{State, Who};
use crate::identity::Identity;

pub(crate) const POSTS: &str = "board-posts.jsonl";
const MIN_ID_PREFIX: usize = 4;
/// Posts returned by one `since` call; the caller continues from its `seq`.
pub(super) const SINCE_BATCH: usize = 50;
/// Peers cannot grow the log beyond these; local posts are always accepted.
const MAX_SYNCED_FILE_BYTES: u64 = 256 * 1024 * 1024;
pub(super) const MAX_LOGS_PER_CHANNEL: usize = 256;
pub(super) const LEASE_MS: std::ops::RangeInclusive<u64> = 60_000..=24 * 60 * 60 * 1000;

/// Log key (`did/log`) to the last position held in a channel.
pub(crate) type Heads = BTreeMap<String, u64>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Action {
    Claim,
    Release,
    Done,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct TaskRequest {
    pub task: String,
    pub action: Action,
    pub lease_ms: u64,
    pub body: String,
}

pub(crate) enum TaskOutcome {
    Waiting,
    Working,
    Done { body: String, at: u64 },
    Returned { reason: String, at: u64 },
    FinishedElsewhere { at: u64 },
}

/// State of a task after all events of its log.
pub(super) struct Task<'a> {
    pub entry: &'a Entry,
    claim: Option<&'a Entry>,
    done: Option<&'a Entry>,
}

impl Task<'_> {
    pub fn status(&self, now: u64) -> &'static str {
        match (self.done, self.claim) {
            (Some(_), _) => "done",
            (None, Some(claim)) if claim.post.until_ms > Some(now) => "claimed",
            _ => "open",
        }
    }

    pub fn view(&self, now: u64, supersessions: &Supersessions<'_>) -> Value {
        let mut view = supersessions.view(self.entry);
        let status = self.status(now);
        view["status"] = json!(status);
        let holder = match status {
            "done" => self.done,
            "claimed" => self.claim,
            _ => None,
        };
        if let Some(holder) = holder {
            view["holder"] = json!(holder.post.agent.name);
            view["holder_daemon"] = json!(holder.post.daemon());
            view["until_ms"] = json!(holder.post.until_ms);
        }
        if let Some(done) = self.done {
            view["result"] = json!(done.post.body);
        }
        view
    }
}

/// Who the channels in question belong to. Each belongs to exactly one.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Scope {
    /// This daemon's operator: channels that were never shared.
    Own,
    /// Members of a private network: channels shared with it now.
    Net(String),
}

#[derive(Default, Debug, PartialEq)]
pub(crate) struct Ingest {
    pub applied: usize,
    /// A post arrived before its predecessors.
    pub gap: bool,
}

struct Draft<'a> {
    channel: &'a str,
    kind: Kind,
    /// Author's daemon, if it is another one.
    by: Option<&'a str>,
    /// Thread and post this replies to.
    parent: Option<(String, String)>,
    until_ms: Option<u64>,
    body: &'a str,
    meta: Meta,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub(super) struct Filter {
    pub all: bool,
    pub meta: Meta,
}

// Keyed by the target's channel, signing daemon, and full id.
#[derive(Default)]
pub(super) struct Supersessions<'a>(HashMap<(&'a str, &'a str, &'a str), &'a Entry>);

impl Supersessions<'_> {
    fn by(&self, entry: &Entry) -> Option<&str> {
        self.0
            .get(&(
                entry.post.channel.as_str(),
                entry.post.from.as_str(),
                entry.id.as_str(),
            ))
            .map(|replacement| replacement.id.as_str())
    }

    pub fn view(&self, entry: &Entry) -> Value {
        entry.view(self.by(entry))
    }
}

struct Listing<'a> {
    filter: &'a Filter,
    supersessions: Supersessions<'a>,
    now: DateTime<Utc>,
}

impl Listing<'_> {
    fn visible(&self, entry: &Entry) -> bool {
        self.filter.all
            || (self.supersessions.by(entry).is_none()
                && entry
                    .post
                    .expires()
                    .is_none_or(|expires| expires > self.now))
    }

    fn includes(&self, entry: &Entry) -> bool {
        self.visible(entry)
            && self
                .filter
                .meta
                .iter()
                .all(|(key, value)| entry.post.meta.get(key) == Some(value))
    }
}

pub(crate) struct Board {
    dir: PathBuf,
    identity: Arc<Identity>,
    log: String,
    entries: Vec<Entry>,
    /// Channel to its heads.
    heads: HashMap<String, Heads>,
    /// Length of the posts file up to the last committed line.
    bytes: u64,
    pub(super) state: State,
}

impl Board {
    pub fn open(dir: PathBuf, identity: Arc<Identity>) -> Result<Self> {
        let path = dir.join(POSTS);
        crate::statefile::restrict_existing(&path);
        let text = match std::fs::read(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        // A crash may leave a partial last line; the next append replaces it.
        let complete = text
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |end| end + 1);
        let mut board = Self {
            state: State::open(dir.clone())?,
            dir,
            identity,
            log: fresh_id(),
            entries: Vec::new(),
            heads: HashMap::new(),
            bytes: complete as u64,
        };
        for (index, line) in text[..complete]
            .split_inclusive(|byte| *byte == b'\n')
            .enumerate()
        {
            let at = || format!("{} line {}", path.display(), index + 1);
            let post: Post =
                serde_json::from_slice(line).with_context(|| format!("parsing {}", at()))?;
            ensure!(post.n == board.head(&post) + 1, "{} is out of order", at());
            let id = post.id()?;
            board.remember(id, post);
        }
        if let Some(log) = board.state.log() {
            board.log = log.into();
        } else if let Some(own) = board
            .entries
            .iter()
            .rfind(|entry| entry.post.from == board.identity.did())
        {
            board.log = own.post.log.clone();
        }
        Ok(board)
    }

    pub fn did(&self) -> &str {
        self.identity.did()
    }

    pub(crate) fn was_shared(&self, channel: &str) -> bool {
        self.state.shares().contains_key(channel)
    }

    pub(crate) fn share(&mut self, channel: &str, net: &str, metadata: bool) -> Result<Value> {
        let active = self.state.shares().get(channel).is_some_and(|s| s.active);
        ensure!(
            metadata
                || active
                || self
                    .in_channel(Some(channel))
                    .all(|entry| entry.post.meta.is_empty()),
            "channel {channel:?} has posts with metadata: members with mistl v0.4.0-beta.3 or \
             earlier would stop receiving posts. Update every member, then add --metadata"
        );
        self.state.share(channel, net, metadata)?;
        let has_posts = self.in_channel(Some(channel)).next().is_some();
        Ok(json!({ "channel": channel, "net": net, "has_posts": has_posts }))
    }

    pub(crate) fn unshare(&mut self, channel: &str) -> Result<()> {
        self.state.unshare(channel)
    }

    pub(crate) fn register_agent(&mut self, name: &str, key: &str) -> Result<Who> {
        let session = self.state.register(name, key)?;
        self.state
            .authenticate(session["token"].as_str().context("missing board token")?)
    }

    pub(crate) fn post_task(
        &mut self,
        who: &Who,
        channel: &str,
        body: &str,
        confirmed_ms: u64,
    ) -> Result<String> {
        let draft = Draft {
            channel,
            kind: Kind::Task,
            by: None,
            parent: None,
            until_ms: None,
            body,
            meta: Meta::new(),
        };
        Ok(self
            .append_at(who, draft, now_ms().max(confirmed_ms))?
            .id
            .clone())
    }

    pub(crate) fn recover_task(
        &self,
        who: &Who,
        channel: &str,
        body: &str,
        confirmed_ms: u64,
        previous: Option<&str>,
    ) -> Option<String> {
        self.in_channel(Some(channel))
            .rev()
            .take_while(|entry| Some(entry.id.as_str()) != previous)
            .find(|entry| {
                let post = &entry.post;
                post.kind == Kind::Task
                    && post.from == self.did()
                    && post.daemon() == self.did()
                    && post.agent == who.agent
                    && post.created_ms >= confirmed_ms
                    && post.body == body
            })
            .map(|entry| entry.id.clone())
    }

    fn head(&self, post: &Post) -> u64 {
        self.heads
            .get(&post.channel)
            .and_then(|heads| heads.get(&post.log_key()))
            .copied()
            .unwrap_or(0)
    }

    fn remember(&mut self, id: String, post: Post) {
        self.heads
            .entry(post.channel.clone())
            .or_default()
            .insert(post.log_key(), post.n);
        self.entries.push(Entry {
            seq: self.last_seq() + 1,
            id,
            post,
        });
    }

    pub fn last_seq(&self) -> u64 {
        self.entries.last().map_or(0, |entry| entry.seq)
    }

    /// Write whole posts or nothing, then remember them.
    fn commit(&mut self, posts: Vec<Post>) -> Result<()> {
        let mut lines = Vec::new();
        let mut ids = Vec::with_capacity(posts.len());
        for post in &posts {
            ids.push(post.id()?);
            serde_json::to_writer(&mut lines, post)?;
            lines.push(b'\n');
        }
        self.write(&lines).context("saving posts")?;
        self.bytes += lines.len() as u64;
        for (id, post) in ids.into_iter().zip(posts) {
            self.remember(id, post);
        }
        Ok(())
    }

    fn write(&self, lines: &[u8]) -> Result<()> {
        crate::statefile::create_private_dir(&self.dir)?;
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(self.dir.join(POSTS))?;
        ensure!(
            file.metadata()?.len() >= self.bytes,
            "{POSTS} was changed outside the daemon; restart it with `mistl daemon restart`"
        );
        // Drop whatever an interrupted append left after the last full line.
        file.set_len(self.bytes)?;
        file.seek(SeekFrom::Start(self.bytes))?;
        if let Err(error) = file.write_all(lines).and_then(|()| file.sync_data()) {
            let _ = file.set_len(self.bytes);
            return Err(error.into());
        }
        #[cfg(unix)]
        if self.bytes == 0 {
            File::open(&self.dir)?.sync_all()?;
        }
        Ok(())
    }

    fn append(&mut self, who: &Who, draft: Draft<'_>) -> Result<&Entry> {
        self.append_at(who, draft, now_ms())
    }

    fn append_at(&mut self, who: &Who, draft: Draft<'_>, created_ms: u64) -> Result<&Entry> {
        check_name("channel", draft.channel)?;
        let (thread, reply_to) = draft.parent.unzip();
        let mut post = Post {
            t: Post::tag(),
            from: self.did().into(),
            log: self.log.clone(),
            n: 0,
            channel: draft.channel.into(),
            kind: draft.kind,
            agent: who.agent.clone(),
            session: who.session.clone(),
            by: draft.by.map(str::to_owned),
            thread,
            reply_to,
            until_ms: draft.until_ms,
            body: draft.body.trim_end().into(),
            created_ms,
            meta: draft.meta,
            signature: String::new(),
        };
        post.n = self.head(&post) + 1;
        let post = post.sign(&self.identity)?;
        self.commit(vec![post])?;
        Ok(self.entries.last().expect("post just saved"))
    }

    pub(super) fn post(
        &mut self,
        who: &Who,
        kind: Kind,
        channel: &str,
        body: &str,
        meta: Meta,
    ) -> Result<Value> {
        let draft = Draft {
            channel,
            kind,
            by: None,
            parent: None,
            until_ms: None,
            body,
            meta: self.prepare_meta(channel, meta)?,
        };
        Ok(self.append(who, draft)?.view(None))
    }

    pub(crate) fn reply(&mut self, who: &Who, id: &str, body: &str, meta: Meta) -> Result<Value> {
        let parent = self.find(id)?;
        let channel = parent.post.channel.clone();
        let draft = Draft {
            channel: &channel,
            kind: Kind::Post,
            by: None,
            parent: Some((parent.thread().into(), parent.id.clone())),
            until_ms: None,
            body,
            meta: self.prepare_meta(&channel, meta)?,
        };
        Ok(self.append(who, draft)?.view(None))
    }

    fn prepare_meta(&self, channel: &str, mut meta: Meta) -> Result<Meta> {
        if !meta.is_empty() {
            self.state.check_metadata(channel)?;
        }
        if let Some(value) = meta.get("expires") {
            ensure!(
                parse_expiry(value).is_some(),
                "expires must be an RFC 3339 date and time with a UTC offset (for example, 2027-01-01T00:00:00Z)"
            );
        }
        if let Some(id) = meta.get_mut("supersedes") {
            let target = self.find(id).context("invalid supersedes target")?;
            ensure!(
                target.post.channel == channel && target.post.from == self.did(),
                "supersedes must refer to a post in #{channel} signed by this daemon"
            );
            *id = target.id.clone();
        }
        Ok(meta)
    }

    /// Look up a post by id or unique id prefix.
    pub fn find(&self, id: &str) -> Result<&Entry> {
        let id = id.to_ascii_lowercase();
        ensure!(
            id.len() >= MIN_ID_PREFIX,
            "post id needs at least {MIN_ID_PREFIX} characters"
        );
        let mut matches = self
            .entries
            .iter()
            .filter(|entry| entry.id.starts_with(&id));
        match (matches.next(), matches.next()) {
            (Some(entry), None) => Ok(entry),
            (None, _) => bail!("no post with id {id:?}"),
            _ => bail!("post id {id:?} is ambiguous; use more characters"),
        }
    }

    /// The whole thread containing `id`, marking it read for `who`.
    pub fn read(&mut self, who: Option<&Who>, id: &str) -> Result<Vec<Value>> {
        let found = self.find(id)?;
        // A synced post names its own thread, so it only joins that thread
        // within its channel.
        let thread: Vec<&Entry> = self
            .in_channel(Some(&found.post.channel))
            .filter(|entry| entry.thread() == found.thread())
            .collect();
        let supersessions = self.supersessions(Some(&found.post.channel));
        let views = thread
            .iter()
            .map(|entry| supersessions.view(entry))
            .collect();
        if let (Some(who), Some(last)) = (who, thread.last()) {
            let last = (*last).clone();
            self.state.mark_read(&who.agent.id, &last)?;
        }
        Ok(views)
    }

    fn is_unread(&self, who: &Who, entry: &Entry) -> bool {
        entry.post.is_news()
            && !(entry.post.agent.id == who.agent.id && entry.post.daemon() == self.did())
            && !self.state.is_read(&who.agent.id, entry)
    }

    fn in_channel<'a, 'b>(
        &'a self,
        channel: Option<&'b str>,
    ) -> impl DoubleEndedIterator<Item = &'a Entry> + use<'a, 'b> {
        self.entries
            .iter()
            .filter(move |entry| channel.is_none_or(|channel| entry.post.channel == channel))
    }

    pub(super) fn supersessions(&self, channel: Option<&str>) -> Supersessions<'_> {
        let mut map = Supersessions::default();
        for entry in self.in_channel(channel) {
            if let Some(target) = entry.post.supersedes() {
                let key = (
                    entry.post.channel.as_str(),
                    entry.post.from.as_str(),
                    target,
                );
                let replacement = map.0.entry(key).or_insert(entry);
                // Choose the same replacement regardless of arrival order.
                if (entry.post.created_ms, &entry.id)
                    > (replacement.post.created_ms, &replacement.id)
                {
                    *replacement = entry;
                }
            }
        }
        map
    }

    pub(crate) fn view(&self, entry: &Entry) -> Value {
        self.supersessions(Some(&entry.post.channel)).view(entry)
    }

    fn listing<'a>(&'a self, channel: Option<&str>, filter: &'a Filter) -> Listing<'a> {
        Listing {
            filter,
            supersessions: self.supersessions(channel),
            now: Utc::now(),
        }
    }

    /// Threads by latest activity, newest first.
    pub(super) fn threads(
        &self,
        who: Option<&Who>,
        channel: Option<&str>,
        filter: &Filter,
    ) -> Vec<Value> {
        struct Thread<'a> {
            first: &'a Entry,
            last: &'a Entry,
            replies: usize,
            unread: usize,
        }
        let mut threads: Vec<Thread> = Vec::new();
        let mut index: HashMap<(&str, &str), usize> = HashMap::new();
        let listing = self.listing(channel, filter);
        for entry in self
            .in_channel(channel)
            .filter(|entry| entry.post.is_news())
        {
            let key = (entry.post.channel.as_str(), entry.thread());
            let at = *index.entry(key).or_insert_with(|| {
                threads.push(Thread {
                    first: entry,
                    last: entry,
                    replies: 0,
                    unread: 0,
                });
                threads.len() - 1
            });
            let thread = &mut threads[at];
            // A synced reply can arrive before the post that opens the thread.
            if entry.post.thread.is_none() {
                thread.first = entry;
            }
            thread.last = entry;
            thread.replies += usize::from(entry.post.reply_to.is_some());
            thread.unread += usize::from(
                who.is_some_and(|who| self.is_unread(who, entry)) && listing.visible(entry),
            );
        }
        threads.sort_by_key(|thread| std::cmp::Reverse(thread.last.seq));
        threads
            .iter()
            .filter(|thread| {
                if thread.first.post.thread.is_none() {
                    listing.includes(thread.first)
                } else {
                    // The first synced reply is only a placeholder until the root arrives.
                    filter.meta.is_empty() && listing.visible(thread.first)
                }
            })
            .map(|thread| {
                let mut view = listing.supersessions.view(thread.first);
                view["replies"] = json!(thread.replies);
                view["updated_ms"] = json!(thread.last.post.created_ms);
                view["unread"] = json!(who.map(|_| thread.unread));
                view
            })
            .collect()
    }

    /// News from other agents that `who` has not read, oldest first.
    pub fn unread(&self, who: &Who, channel: Option<&str>) -> Vec<Value> {
        let filter = Filter::default();
        let listing = self.listing(channel, &filter);
        self.in_channel(channel)
            .filter(|entry| self.is_unread(who, entry) && listing.visible(entry))
            .map(|entry| listing.supersessions.view(entry))
            .collect()
    }

    /// Posts containing every word of `query` in any letter case, newest first.
    pub(super) fn search(
        &self,
        query: &str,
        channel: Option<&str>,
        filter: &Filter,
    ) -> Result<Vec<Value>> {
        let query = query.to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        ensure!(!words.is_empty(), "search text is empty");
        let listing = self.listing(channel, filter);
        Ok(self
            .in_channel(channel)
            .rev()
            .filter(|entry| listing.includes(entry))
            .filter(|entry| {
                let body = entry.post.body.to_lowercase();
                words.iter().all(|word| body.contains(word))
            })
            .map(|entry| listing.supersessions.view(entry))
            .collect())
    }

    /// Id and text of everything semantic search covers.
    pub(super) fn texts(&self, channel: Option<&str>, filter: &Filter) -> Vec<(String, String)> {
        let listing = self.listing(channel, filter);
        self.in_channel(channel)
            .filter(|entry| {
                entry.post.is_news() && !entry.post.body.is_empty() && listing.includes(entry)
            })
            .map(|entry| (entry.id.clone(), entry.post.body.clone()))
            .collect()
    }

    pub(super) fn ranked(
        &self,
        ranked: Vec<(String, f32)>,
        channel: Option<&str>,
        filter: &Filter,
        limit: usize,
    ) -> Value {
        let listing = self.listing(channel, filter);
        let entries: HashMap<_, _> = self
            .in_channel(channel)
            .map(|entry| (entry.id.as_str(), entry))
            .collect();
        let found: Vec<_> = ranked
            .into_iter()
            .filter_map(|(id, score)| Some((*entries.get(id.as_str())?, score)))
            .filter(|(entry, _)| listing.includes(entry))
            .collect();
        let total = found.len();
        let posts: Vec<_> = found
            .into_iter()
            .take(limit)
            .map(|(entry, score)| {
                let mut view = listing.supersessions.view(entry);
                view["score"] = json!(score);
                view
            })
            .collect();
        json!({ "posts": posts, "total": total })
    }

    /// The next posts after `after` and the position to continue from.
    /// Without `after`, only the current position.
    pub fn since(&self, after: Option<u64>, channel: Option<&str>) -> (Vec<Value>, u64) {
        let Some(after) = after else {
            return (Vec::new(), self.last_seq());
        };
        let found: Vec<&Entry> = self
            .in_channel(channel)
            .filter(|entry| entry.seq > after)
            .take(SINCE_BATCH)
            .collect();
        let seq = match found.last() {
            Some(last) if found.len() == SINCE_BATCH => last.seq,
            _ => self.last_seq(),
        };
        if found.is_empty() {
            return (Vec::new(), seq);
        }
        let supersessions = self.supersessions(channel);
        (
            found
                .into_iter()
                .map(|entry| supersessions.view(entry))
                .collect(),
            seq,
        )
    }

    /// Tasks in posting order.
    pub(super) fn tasks(&self, channel: Option<&str>) -> Vec<Task<'_>> {
        let mut tasks: Vec<Task> = Vec::new();
        let mut index: HashMap<&str, usize> = HashMap::new();
        for entry in self.in_channel(channel) {
            let post = &entry.post;
            if post.kind == Kind::Task {
                index.insert(&entry.id, tasks.len());
                tasks.push(Task {
                    entry,
                    claim: None,
                    done: None,
                });
                continue;
            }
            let Some(task) = post
                .reply_to
                .as_deref()
                .and_then(|id| index.get(id))
                .map(|at| &mut tasks[*at])
                .filter(|task| {
                    task.entry.post.from == post.from && task.entry.post.channel == post.channel
                })
            else {
                continue;
            };
            match post.kind {
                Kind::Claim => task.claim = Some(entry),
                Kind::Release => task.claim = None,
                Kind::Done => task.done = Some(entry),
                Kind::Post | Kind::Task => {}
            }
        }
        tasks
    }

    /// Resume outstanding work first, then try only tasks this worker has never taken.
    pub fn worker_tasks(&self, channel: &str, agent: &str, now: u64) -> Vec<(String, bool)> {
        let mine =
            |entry: &Entry| entry.post.agent.id == agent && entry.post.daemon() == self.did();
        let tried: HashSet<_> = self
            .in_channel(Some(channel))
            .filter(|entry| entry.post.kind == Kind::Claim && mine(entry))
            .filter_map(|entry| Some((entry.post.from.as_str(), entry.post.reply_to.as_deref()?)))
            .collect();
        let mut resume = Vec::new();
        let mut fresh = Vec::new();
        for task in self.tasks(Some(channel)) {
            if task.done.is_some() {
                continue;
            }
            let entry = task.entry;
            if task.claim.is_some_and(mine) {
                resume.push((entry.id.clone(), true));
            } else if task.status(now) == "open"
                && !tried.contains(&(entry.post.from.as_str(), entry.id.as_str()))
            {
                fresh.push((entry.id.clone(), false));
            }
        }
        resume.extend(fresh);
        resume
    }

    pub fn has_task(&self, channel: &str, id: &str) -> bool {
        id.len() == 32
            && id.bytes().all(|b| b.is_ascii_hexdigit())
            && self
                .find(id)
                .is_ok_and(|entry| entry.post.kind == Kind::Task && entry.post.channel == channel)
    }

    /// A retried release can arrive after its reply was saved but before the
    /// task owner acknowledged it. Remote claim events may still be in transit.
    pub fn needs_release_reply(&self, id: &str, agent: &str, body: &str) -> Result<bool> {
        let task = self.task(id)?;
        let mine = |e: &Entry| e.post.agent.id == agent && e.post.daemon() == self.did();
        if task.done.is_some()
            || (task.entry.post.from == self.did() && !task.claim.is_some_and(mine))
        {
            return Ok(false);
        }
        Ok(!self
            .in_channel(Some(&task.entry.post.channel))
            .rev()
            .any(|e| {
                e.post.kind == Kind::Post
                    && e.post.reply_to.as_ref() == Some(&task.entry.id)
                    && mine(e)
                    && e.post.body == body
            }))
    }

    pub(super) fn task(&self, id: &str) -> Result<Task<'_>> {
        let entry = self.find(id)?;
        ensure!(entry.post.kind == Kind::Task, "{} is not a task", entry.id);
        self.tasks(Some(&entry.post.channel))
            .into_iter()
            .find(|task| task.entry.id == entry.id)
            .context("missing task")
    }

    pub(crate) fn task_outcome(&self, id: &str, agent: &str) -> TaskOutcome {
        let Ok(task) = self.task(id) else {
            return TaskOutcome::Waiting;
        };
        let agent_id = self.state.agent_id(agent);
        let mine = |entry: &Entry| {
            entry.post.daemon() == self.did()
                && entry.post.agent.name == agent
                && agent_id == Some(entry.post.agent.id.as_str())
        };
        let events = self
            .in_channel(Some(&task.entry.post.channel))
            .filter(|entry| entry.post.reply_to.as_deref() == Some(id));
        let mut reason = "";
        let mut claimed = false;
        for event in events.filter(|entry| mine(entry)) {
            match event.post.kind {
                Kind::Claim => claimed = true,
                Kind::Post => reason = &event.post.body,
                Kind::Release if claimed && event.post.from == task.entry.post.from => {
                    return TaskOutcome::Returned {
                        reason: reason.into(),
                        at: event.post.created_ms,
                    };
                }
                _ => {}
            }
        }
        match task.done {
            Some(done) if mine(done) => TaskOutcome::Done {
                body: done.post.body.clone(),
                at: done.post.created_ms,
            },
            Some(done) => TaskOutcome::FinishedElsewhere {
                at: done.post.created_ms,
            },
            None if task.claim.is_some_and(mine) => TaskOutcome::Working,
            None => TaskOutcome::Waiting,
        }
    }

    /// Decide and record a request for a task of this daemon. `by` is the
    /// requesting agent's daemon if it is another one. Repeating a request
    /// whose answer was lost is safe.
    pub fn update_task(
        &mut self,
        who: &Who,
        by: Option<&str>,
        request: &TaskRequest,
    ) -> Result<Option<u64>> {
        let now = now_ms();
        let task = self.task(&request.task)?;
        ensure!(
            task.entry.post.from == self.did(),
            "the task belongs to another daemon"
        );
        let daemon = by.unwrap_or(self.did());
        let mine =
            |entry: &Entry| entry.post.agent.id == who.agent.id && entry.post.daemon() == daemon;
        if let Some(done) = task.done {
            ensure!(
                request.action == Action::Done && mine(done),
                "task is already done by {}",
                done.post.agent.name
            );
            return Ok(None);
        }
        let (kind, until_ms) = match request.action {
            Action::Claim => {
                ensure!(
                    LEASE_MS.contains(&request.lease_ms),
                    "a claim lasts from 1 minute to 24 hours"
                );
                if let Some(claim) = task.claim {
                    ensure!(
                        mine(claim) || task.status(now) == "open",
                        "task is claimed by {}",
                        claim.post.agent.name
                    );
                }
                (Kind::Claim, Some(now + request.lease_ms))
            }
            // Finishing late is fine as long as nobody else took over.
            Action::Release | Action::Done => {
                ensure!(
                    task.claim.is_some_and(mine),
                    "task is not claimed by {}",
                    who.agent.name
                );
                let kind = match request.action {
                    Action::Done => Kind::Done,
                    _ => Kind::Release,
                };
                (kind, None)
            }
        };
        let id = task.entry.id.clone();
        let channel = task.entry.post.channel.clone();
        let draft = Draft {
            channel: &channel,
            kind,
            by,
            parent: Some((id.clone(), id)),
            until_ms,
            body: &request.body,
            meta: Meta::new(),
        };
        self.append(who, draft)?;
        Ok(until_ms)
    }

    /// [`Self::update_task`] for an agent of a peer on `net`.
    pub fn update_task_for_peer(
        &mut self,
        net: &str,
        peer: &str,
        who: &Who,
        request: &TaskRequest,
    ) -> Result<Option<u64>> {
        // Same answer as for a missing post: nothing about other channels leaks.
        ensure!(
            self.find(&request.task)
                .is_ok_and(|task| self.state.shared_with(&task.post.channel, net)),
            "no such task"
        );
        self.update_task(who, Some(peer), request)
    }

    /// Channels currently shared with `net`.
    pub fn shared_channels(&self, net: &str) -> Vec<String> {
        self.state
            .shares()
            .iter()
            .filter(|(_, share)| share.active && share.net == net)
            .map(|(channel, _)| channel.clone())
            .collect()
    }

    /// What this daemon holds of a channel, if it is shared with `net`.
    pub fn have(&self, net: &str, channel: &str) -> Option<Heads> {
        self.state
            .shared_with(channel, net)
            .then(|| self.heads.get(channel).cloned().unwrap_or_default())
    }

    /// Posts of `channel` missing from `have`, up to one message, and whether
    /// there are more.
    pub fn missing(&self, channel: &str, have: &Heads) -> (Vec<Post>, bool) {
        // Versions without metadata take nothing of a log from its first post
        // with it on. Those posts go last, so that they do not fill every
        // message and hold back the logs that such a version can still read.
        let mut held = HashSet::new();
        let (last, first): (Vec<_>, Vec<_>) = self
            .in_channel(Some(channel))
            .filter(|entry| entry.post.n > have.get(&entry.post.log_key()).copied().unwrap_or(0))
            .partition(|entry| {
                let log = (entry.post.from.as_str(), entry.post.log.as_str());
                if !entry.post.meta.is_empty() {
                    held.insert(log);
                }
                held.contains(&log)
            });
        one_message(first.into_iter().chain(last))
    }

    /// This daemon's own posts in `channel` after `seq`, up to one message.
    pub fn own_since(&self, channel: &str, seq: u64) -> Vec<Post> {
        one_message(
            self.in_channel(Some(channel))
                .filter(|entry| entry.seq > seq && entry.post.from == self.did()),
        )
        .0
    }

    /// Store the posts a peer on `net` sent, as far as each continues its log.
    pub fn ingest(&mut self, net: &str, channel: &str, posts: &[Value]) -> Result<Ingest> {
        let Some(mut heads) = self.have(net, channel) else {
            return Ok(Ingest::default());
        };
        ensure!(
            self.bytes < MAX_SYNCED_FILE_BYTES,
            "the board is full; no longer accepting posts from peers"
        );
        let posts = posts.iter().filter_map(|value| match Post::verify(value) {
            Ok(post) => (post.channel == channel).then_some(post),
            Err(error) => {
                tracing::debug!(%net, %error, "dropped board post");
                None
            }
        });
        let mut result = Ingest::default();
        let mut accepted = Vec::new();
        for post in posts {
            let key = post.log_key();
            let head = heads.get(&key).copied().unwrap_or(0);
            if post.n <= head {
                continue;
            }
            if post.n > head + 1 {
                result.gap = true;
                continue;
            }
            if head == 0 && heads.len() >= MAX_LOGS_PER_CHANNEL {
                continue;
            }
            heads.insert(key, post.n);
            accepted.push(post);
        }
        result.applied = accepted.len();
        self.commit_foreign(accepted)?;
        Ok(result)
    }

    /// Commit posts that were not written here just now.
    fn commit_foreign(&mut self, posts: Vec<Post>) -> Result<()> {
        // An earlier log of this daemon may go on elsewhere. Never continue it.
        if posts
            .iter()
            .any(|post| post.from == self.did() && post.log != self.log)
        {
            let log = self.log.clone();
            self.state.keep_log(&log)?;
        }
        if !posts.is_empty() {
            self.commit(posts)?;
        }
        Ok(())
    }

    fn belongs(&self, channel: &str, scope: &Scope) -> bool {
        match scope {
            Scope::Own => !self.state.shares().contains_key(channel),
            Scope::Net(net) => self.state.shared_with(channel, net),
        }
    }

    /// Channels of `scope` and what is held of them.
    pub(super) fn channels(&self, scope: &Scope) -> BTreeMap<String, Heads> {
        self.state
            .shares()
            .keys()
            .chain(self.heads.keys())
            .filter(|channel| self.belongs(channel, scope))
            .map(|channel| {
                let heads = self.heads.get(channel).cloned().unwrap_or_default();
                (channel.clone(), heads)
            })
            .collect()
    }

    /// Key of the log this daemon writes now.
    pub(super) fn own_log(&self) -> String {
        format!("{}/{}", self.did(), self.log)
    }

    /// Posts `from..=to` of one log in `channel`.
    pub(super) fn section(&self, channel: &str, log: &str, from: u64, to: u64) -> Vec<Post> {
        self.in_channel(Some(channel))
            .filter(|entry| (from..=to).contains(&entry.post.n) && entry.post.log_key() == log)
            .map(|entry| entry.post.clone())
            .collect()
    }

    /// Store verified posts from the vault of `scope`.
    pub(super) fn restore(&mut self, scope: &Scope, mut posts: Vec<Post>) -> Result<usize> {
        // A channel may have been shared or unshared since they were requested.
        posts.retain(|post| self.belongs(&post.channel, scope));
        if posts.is_empty() {
            return Ok(0);
        }
        ensure!(
            self.bytes < MAX_SYNCED_FILE_BYTES,
            "the board is full; no longer restoring posts"
        );
        posts.sort_by(|a, b| {
            (&a.channel, &a.from, &a.log, a.n).cmp(&(&b.channel, &b.from, &b.log, b.n))
        });
        // By time across all logs, keeping the order within each.
        let mut next: HashMap<(String, String), (u64, u64)> = HashMap::new();
        let mut timed = Vec::new();
        for post in posts {
            let (n, time) = next
                .entry((post.channel.clone(), post.log_key()))
                .or_insert_with(|| (self.head(&post) + 1, 0));
            if post.n != *n {
                continue;
            }
            *n += 1;
            *time = post.created_ms.max(*time);
            timed.push((*time, post));
        }
        timed.sort_by_key(|(time, _)| *time);
        let posts: Vec<Post> = timed.into_iter().map(|(_, post)| post).collect();
        let count = posts.len();
        self.commit_foreign(posts)?;
        Ok(count)
    }
}

fn one_message<'a>(entries: impl Iterator<Item = &'a Entry>) -> (Vec<Post>, bool) {
    let mut bytes = 0;
    let mut posts = Vec::new();
    for entry in entries {
        bytes += serde_json::to_vec(&entry.post).map_or(MAX_POST_BYTES, |post| post.len() + 1);
        if bytes > MAX_POST_BYTES && !posts.is_empty() {
            return (posts, true);
        }
        posts.push(entry.post.clone());
    }
    (posts, false)
}
