//! Bulletin board and task list for the agents that use this daemon.
//!
//! A channel belongs either to this daemon's operator or to the private
//! AgentNet network it was shared with. [`crate::agentnet`] syncs shared
//! channels in real time, and [`vault`] keeps durable copies. Agents only deal
//! with the local board, which both keep up to date.

pub mod cli;
mod credentials;
mod mcp;
mod post;
pub(crate) mod rollback;
mod semantic;
mod state;
mod store;
pub(crate) mod vault;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{OnceCell, watch};

use crate::daemon::AppState;
use crate::identity::Identity;

pub(crate) use crate::net::peer_auth::now_ms;
use post::Meta;
pub(crate) use post::{Author, MAX_BODY_BYTES, Post, check_name, fresh_id};
pub(crate) use state::Who;
use store::Filter;
pub(crate) use store::POSTS;
pub(crate) use store::{Action, Board, Heads, Scope, TaskOutcome, TaskRequest};

const DEFAULT_LIMIT: usize = 20;
const DEFAULT_LEASE_MINUTES: u64 = 30;
/// Tasks of other daemons tried by one claim without a task id.
const MAX_REMOTE_CLAIMS: usize = 3;

pub(crate) struct Service {
    board: Arc<Mutex<Board>>,
    /// Bumped by changes that AgentNet should pass on.
    changed: watch::Sender<u64>,
    vectors: tokio::sync::Mutex<semantic::Vectors>,
    archive: vault::Archive,
}

static SERVICE: OnceCell<Arc<Service>> = OnceCell::const_new();

/// Opened on first use; a failed open is retried by the next call.
pub(crate) async fn service(state: &AppState) -> Result<Arc<Service>> {
    SERVICE
        .get_or_try_init(|| async {
            let identity = crate::identity::current(state).await?;
            let dir = crate::config::data_dir()?;
            tokio::task::spawn_blocking(move || Service::open(dir, identity)).await?
        })
        .await
        .cloned()
}

impl Service {
    pub fn open(dir: PathBuf, identity: Arc<Identity>) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            vectors: tokio::sync::Mutex::new(semantic::Vectors::new(dir.clone())),
            archive: vault::Archive::new(dir.clone()),
            board: Arc::new(Mutex::new(Board::open(dir, identity)?)),
            changed: watch::Sender::new(0),
        }))
    }

    /// Use the board off the async threads; writes wait for the disk.
    pub async fn with<T: Send + 'static>(
        &self,
        run: impl FnOnce(&mut Board) -> T + Send + 'static,
    ) -> Result<T> {
        let board = self.board.clone();
        Ok(
            tokio::task::spawn_blocking(move || run(&mut board.lock().expect("board state")))
                .await?,
        )
    }

    pub fn notify(&self) {
        self.changed.send_modify(|version| *version += 1);
    }

    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }
}

/// Setup for AgentNet's sync tests, announced like the matching commands.
#[cfg(test)]
impl Service {
    pub async fn agent_for_test(&self, name: &'static str) -> Who {
        self.with(move |board| {
            let session = board.state.register(name, &"k".repeat(64)).unwrap();
            let token = session["token"].as_str().unwrap();
            board.state.authenticate(token).unwrap()
        })
        .await
        .unwrap()
    }

    pub async fn share_for_test(&self, channel: &'static str, net: &str) {
        let net = net.to_owned();
        self.with(move |board| board.state.share(channel, &net, true).unwrap())
            .await
            .unwrap();
        self.notify();
    }

    pub async fn post_for_test(&self, who: &Who, channel: &str, body: &str, task: bool) -> String {
        self.post_with_meta_for_test(who, channel, body, task, Meta::new())
            .await
    }

    pub async fn post_with_meta_for_test(
        &self,
        who: &Who,
        channel: &str,
        body: &str,
        task: bool,
        meta: Meta,
    ) -> String {
        let (who, channel, body) = (who.clone(), channel.to_owned(), body.to_owned());
        let kind = if task {
            post::Kind::Task
        } else {
            post::Kind::Post
        };
        let post = self
            .with(move |board| board.post(&who, kind, &channel, &body, meta).unwrap())
            .await
            .unwrap();
        self.notify();
        post["id"].as_str().unwrap().into()
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct Args {
    /// Session token of the acting agent.
    token: Option<String>,
    name: Option<String>,
    key: Option<String>,
    channel: Option<String>,
    id: Option<String>,
    body: Option<String>,
    query: Option<String>,
    semantic: bool,
    #[serde(flatten)]
    filter: Filter,
    limit: Option<usize>,
    after_seq: Option<u64>,
    lease_minutes: Option<u64>,
    net: Option<String>,
    /// Allow metadata in the channel to share.
    metadata: bool,
}

impl Args {
    fn who(&self, board: &Board) -> Result<Who> {
        board.state.authenticate(
            self.token
                .as_deref()
                .context("no agent is selected (run `mistl agent register NAME`)")?,
        )
    }

    /// The acting agent, if one is selected at all.
    fn reader(&self, board: &Board) -> Result<Option<Who>> {
        self.token.as_ref().map(|_| self.who(board)).transpose()
    }

    fn page(&self, name: &str, mut items: Vec<Value>) -> Value {
        let total = items.len();
        items.truncate(self.limit.unwrap_or(DEFAULT_LIMIT));
        json!({ name: items, "total": total })
    }
}

fn need<'a>(value: &'a Option<String>, what: &str) -> Result<&'a str> {
    value.as_deref().with_context(|| format!("missing {what}"))
}

pub(crate) async fn handle(cmd: &str, args: Value, state: &Arc<AppState>) -> Result<Value> {
    if cmd.starts_with("board.backup.") {
        return vault::handle(cmd, args, &service(state).await?, state).await;
    }
    let args: Args = serde_json::from_value(args).context("invalid board arguments")?;
    if cmd == "board.share" {
        let channel = need(&args.channel, "channel")?;
        let net = need(&args.net, "network")?;
        ensure!(
            crate::agentnet::has_private_network(net).await?,
            "no private network {net:?} (see `mistl agentnet net list`)"
        );
        return crate::companion::service(state)
            .await?
            .share(channel, net, args.metadata)
            .await;
    }
    let service = service(state).await?;
    match cmd {
        "board.search" if args.semantic => semantic_search(&service, args, state).await,
        "board.task.claim" | "board.task.release" | "board.task.done" => {
            let action = match cmd {
                "board.task.claim" => Action::Claim,
                "board.task.release" => Action::Release,
                _ => Action::Done,
            };
            task_action(&service, action, args, state).await
        }
        _ => {
            let name = cmd.to_string();
            let mut result = service
                .with(move |board| run(board, &name, &args))
                .await??;
            if cmd == "board.shares"
                && let Some(shares) = result["shares"].as_object_mut()
            {
                for (channel, share) in shares.iter_mut().filter(|(_, s)| s["active"] == true) {
                    let net = share["net"].as_str().unwrap_or_default();
                    share["vault"] = json!(service.archive.shared(net, channel));
                }
            }
            if matches!(cmd, "board.post" | "board.reply" | "board.task.add") {
                service.notify();
            }
            Ok(result)
        }
    }
}

/// Commands that only touch the local board.
fn run(board: &mut Board, cmd: &str, args: &Args) -> Result<Value> {
    let channel = args.channel.as_deref();
    match cmd {
        "board.agent.register" => board.state.register(
            need(&args.name, "agent name")?,
            need(&args.key, "agent key")?,
        ),
        "board.agent.ls" => Ok(json!({ "agents": board.state.agents() })),
        "board.agent.whoami" => {
            let who = args.who(board)?;
            Ok(json!({
                "name": who.agent.name, "agent_id": who.agent.id, "session_id": who.session,
                "daemon": board.did(),
            }))
        }
        "board.post" | "board.task.add" => {
            let kind = match cmd {
                "board.post" => post::Kind::Post,
                _ => post::Kind::Task,
            };
            let who = args.who(board)?;
            board.post(
                &who,
                kind,
                need(&args.channel, "channel")?,
                need(&args.body, "post text")?,
                args.filter.meta.clone(),
            )
        }
        "board.reply" => {
            let who = args.who(board)?;
            board.reply(
                &who,
                need(&args.id, "post id")?,
                need(&args.body, "post text")?,
                args.filter.meta.clone(),
            )
        }
        "board.read" => {
            let who = args.reader(board)?;
            Ok(json!({ "posts": board.read(who.as_ref(), need(&args.id, "post id")?)? }))
        }
        "board.ls" => {
            let who = args.reader(board)?;
            Ok(args.page(
                "threads",
                board.threads(who.as_ref(), channel, &args.filter),
            ))
        }
        "board.search" => {
            let found = board.search(need(&args.query, "search text")?, channel, &args.filter)?;
            Ok(args.page("posts", found))
        }
        "board.unread" => {
            let who = args.who(board)?;
            Ok(args.page("posts", board.unread(&who, channel)))
        }
        "board.since" => {
            let (posts, seq) = board.since(args.after_seq, channel);
            Ok(json!({ "posts": posts, "seq": seq }))
        }
        "board.task.ls" => {
            let now = now_ms();
            let supersessions = board.supersessions(channel);
            let tasks = board
                .tasks(channel)
                .iter()
                .filter(|task| args.filter.all || task.status(now) != "done")
                .map(|task| task.view(now, &supersessions))
                .collect();
            Ok(args.page("tasks", tasks))
        }
        "board.unshare" => {
            let channel = need(&args.channel, "channel")?;
            board.unshare(channel)?;
            Ok(json!({ "channel": channel, "shared": false }))
        }
        "board.shares" => Ok(json!({ "shares": board.state.shares() })),
        _ => bail!("unknown command: {cmd}"),
    }
}

/// A task without its id in the request means the oldest open one.
async fn task_action(
    service: &Service,
    action: Action,
    args: Args,
    state: &Arc<AppState>,
) -> Result<Value> {
    let lease_ms = args
        .lease_minutes
        .unwrap_or(DEFAULT_LEASE_MINUTES)
        .saturating_mul(60_000);
    let given = args.id.is_some();
    let (who, candidates) = service
        .with(move |board| -> Result<_> {
            let who = args.who(board)?;
            let target = |entry: &post::Entry| {
                let net = board.state.shares().get(&entry.post.channel);
                (
                    entry.id.clone(),
                    entry.post.from.clone(),
                    (entry.post.from != board.did())
                        .then(|| net.filter(|share| share.active).map(|s| s.net.clone())),
                )
            };
            let candidates = match (&args.id, action) {
                (Some(id), _) => vec![target(board.task(id)?.entry)],
                (None, Action::Claim) => {
                    let now = now_ms();
                    board
                        .tasks(args.channel.as_deref())
                        .iter()
                        .filter(|task| task.status(now) == "open")
                        .map(|task| target(task.entry))
                        .collect()
                }
                (None, _) => bail!("missing task id"),
            };
            Ok(((who, args.body.unwrap_or_default()), candidates))
        })
        .await??;
    let (who, body) = who;
    ensure!(!candidates.is_empty(), "no open task");
    let mut last_error = None;
    let mut remote = 0;
    for (task, owner, net) in candidates {
        let request = TaskRequest {
            task: task.clone(),
            action,
            lease_ms,
            body: body.clone(),
        };
        let result = match net {
            None => {
                let who = who.clone();
                let result = service
                    .with(move |board| board.update_task(&who, None, &request))
                    .await?;
                if result.is_ok() {
                    service.notify();
                }
                result
            }
            Some(_) if !given && remote == MAX_REMOTE_CLAIMS => continue,
            Some(None) => Err(anyhow::anyhow!(
                "the task belongs to another daemon and its channel is no longer shared"
            )),
            Some(Some(net)) => {
                remote += 1;
                crate::agentnet::board_task(state, &net, &owner, &who, request).await
            }
        };
        match result {
            Ok(until_ms) => {
                let mut view = service
                    .with(move |board| board.find(&task).map(|entry| board.view(entry)))
                    .await??;
                view["until_ms"] = json!(until_ms);
                view["status"] = json!(match action {
                    Action::Claim => "claimed",
                    Action::Release => "open",
                    Action::Done => "done",
                });
                return Ok(view);
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.expect("at least one candidate"))
}

async fn semantic_search(service: &Service, args: Args, state: &Arc<AppState>) -> Result<Value> {
    let model = state.config().board.embedding_model.trim().to_string();
    ensure!(
        !model.is_empty(),
        "semantic search needs an embedding model: \
         `mistl config set board.embedding_model MODEL` (post text is sent to its provider)"
    );
    state.network.require_online()?;
    let query = need(&args.query, "search text")?.to_string();
    ensure!(!query.trim().is_empty(), "search text is empty");
    let (channel, filter) = (args.channel.clone(), args.filter.clone());
    let texts = service
        .with(move |board| board.texts(channel.as_deref(), &filter))
        .await?;
    let ranked = service
        .vectors
        .lock()
        .await
        .rank(&model, &query, texts, |batch| {
            crate::ai::embed(state, &model, batch)
        })
        .await?;
    service
        .with(move |board| {
            board.ranked(
                ranked,
                args.channel.as_deref(),
                &args.filter,
                args.limit.unwrap_or(DEFAULT_LIMIT),
            )
        })
        .await
}

#[cfg(test)]
mod tests;
