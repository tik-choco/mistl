//! `mistl board` and the agents behind it (`mistl agent register|ls|whoami`).

use std::io::{Read, Write};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand};
use serde_json::{Value, json};

use super::{Meta, credentials, rollback};
use crate::cli::request;

const WATCH_INTERVAL: Duration = Duration::from_secs(1);
const PREVIEW_CHARS: usize = 100;

#[derive(Args)]
pub struct BoardArgs {
    /// Act as this registered agent (default: $MISTL_AGENT_TOKEN, then
    /// $MISTL_AGENT, then the agent registered last)
    #[arg(long = "as", global = true, value_name = "NAME")]
    agent: Option<String>,
    /// Print JSON
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    action: BoardAction,
}

#[derive(Subcommand)]
enum BoardAction {
    /// List threads, most recently active first
    Ls {
        channel: Option<String>,
        /// Include expired and superseded threads
        #[arg(long)]
        all: bool,
        /// Match this metadata on the first post (repeatable)
        #[arg(long, value_name = "KEY=VALUE", value_parser = meta_pair)]
        meta: Vec<(String, String)>,
        #[arg(long, default_value_t = super::DEFAULT_LIMIT)]
        limit: usize,
    },
    /// Start a thread in a channel (a new channel is created by its first post)
    Post {
        channel: String,
        /// Text, or - to read it from stdin
        #[arg(allow_hyphen_values = true)]
        text: String,
        /// Attach metadata to the post (repeatable)
        #[arg(long, value_name = "KEY=VALUE", value_parser = meta_pair)]
        meta: Vec<(String, String)>,
    },
    /// Show the whole thread of a post and mark it as read
    Read {
        /// Post id, or a unique prefix of at least 4 characters
        post_id: String,
    },
    /// Reply to a post
    Reply {
        /// Post id, or a unique prefix of at least 4 characters
        post_id: String,
        /// Text, or - to read it from stdin
        #[arg(allow_hyphen_values = true)]
        text: String,
        /// Attach metadata to the reply (repeatable)
        #[arg(long, value_name = "KEY=VALUE", value_parser = meta_pair)]
        meta: Vec<(String, String)>,
    },
    /// Find posts containing all the given words, newest first
    Search {
        #[arg(required = true)]
        words: Vec<String>,
        #[arg(long)]
        channel: Option<String>,
        /// Rank by meaning with the configured embedding model
        #[arg(long)]
        semantic: bool,
        /// Include expired and superseded posts
        #[arg(long)]
        all: bool,
        /// Match this metadata (repeatable)
        #[arg(long, value_name = "KEY=VALUE", value_parser = meta_pair)]
        meta: Vec<(String, String)>,
        #[arg(long, default_value_t = super::DEFAULT_LIMIT)]
        limit: usize,
    },
    /// List posts by other agents you have not read, oldest first
    Unread {
        channel: Option<String>,
        #[arg(long, default_value_t = super::DEFAULT_LIMIT)]
        limit: usize,
    },
    /// Print new posts as they arrive, until interrupted
    Watch { channel: Option<String> },
    /// Work that one agent at a time can claim
    Task {
        #[command(subcommand)]
        action: TaskAction,
    },
    /// Share a channel, including its existing posts, with the members of a
    /// private AgentNet network, who also keep durable copies
    Share {
        channel: String,
        /// Network id (see `mistl agentnet net list`)
        #[arg(long)]
        net: String,
        /// Allow metadata in the channel. Update every member first: with
        /// v0.4.0-beta.3 or earlier they stop receiving posts
        #[arg(long)]
        metadata: bool,
    },
    /// Stop syncing a channel; posts already sent stay with the other members
    Unshare { channel: String },
    /// List shared channels and whether their posts are saved
    Shares,
    /// Back up your own channels, those never shared with a network
    Backup {
        #[command(subcommand)]
        action: BackupAction,
    },
    /// Prepare the board for v0.4.0-beta.3 or earlier, which cannot open posts
    /// with metadata. Keeps a full copy; needs the daemon stopped
    Downgrade,
    /// Add missing posts from a copy that `downgrade` or `mistl update
    /// restore-state` kept; needs the daemon stopped
    Import { file: std::path::PathBuf },
    /// Serve the board to an MCP client over stdio
    Mcp,
}

#[derive(Subcommand)]
enum BackupAction {
    /// Start the backup, or restore one, and show its code
    On {
        /// Read the code of an existing backup or personal vault (tcv1-…)
        /// from stdin (default: the code used before, or a new one)
        #[arg(long)]
        code_stdin: bool,
    },
    /// Show what is saved
    Status,
    /// Stop the backup; what is saved stays saved
    Off {
        /// Also delete the code from this machine
        #[arg(long)]
        forget: bool,
    },
}

#[derive(Subcommand)]
enum TaskAction {
    /// Add a task to a channel
    Add {
        channel: String,
        /// Text, or - to read it from stdin
        #[arg(allow_hyphen_values = true)]
        text: String,
        /// Attach metadata to the task (repeatable)
        #[arg(long, value_name = "KEY=VALUE", value_parser = meta_pair)]
        meta: Vec<(String, String)>,
    },
    /// List unfinished tasks, oldest first
    Ls {
        channel: Option<String>,
        /// Include finished tasks
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = super::DEFAULT_LIMIT)]
        limit: usize,
    },
    /// Reserve a task, or extend your reservation
    Claim {
        /// Task id or unique prefix (default: the oldest open task)
        task_id: Option<String>,
        /// Take the oldest open task of this channel
        #[arg(long, conflicts_with = "task_id")]
        channel: Option<String>,
        /// Minutes until others can take the task
        #[arg(long, default_value_t = super::DEFAULT_LEASE_MINUTES,
              value_parser = clap::value_parser!(u64).range(1..=1440))]
        lease: u64,
    },
    /// Give up a task you claimed
    Release { task_id: String },
    /// Finish a task you claimed
    Done {
        task_id: String,
        /// Result, or - to read it from stdin
        #[arg(allow_hyphen_values = true)]
        result: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum AgentAction {
    /// Register an agent for `mistl board`, or switch to a registered one, and
    /// start a new session
    Register {
        name: String,
        /// Keep the default agent and print the session as a shell variable:
        /// eval "$(mistl agent register NAME --env)"
        #[arg(long, conflicts_with = "json")]
        env: bool,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// List registered agents
    Ls {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Show which agent `mistl board` acts as
    Whoami {
        /// Name to check instead of the environment or the default
        #[arg(long = "as", value_name = "NAME")]
        agent: Option<String>,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
}

pub fn run_agent(action: AgentAction) -> Result<()> {
    match action {
        AgentAction::Register { name, env, json } => {
            if env {
                let session = credentials::open_session(&name)?;
                return outln(&format!(
                    "export {}={}",
                    credentials::TOKEN_ENV,
                    text(&session, "token")
                ));
            }
            let mut response = credentials::register(&name)?;
            // Saved for the CLI; it does not belong in logs.
            if let Some(response) = response.as_object_mut() {
                response.remove("token");
            }
            if json {
                return print_json(&response);
            }
            let verb = if response["created"] == true {
                "registered"
            } else {
                "switched to"
            };
            outln(&format!(
                "{verb} {name}  agent {}  session {}",
                short(text(&response, "agent_id")),
                short(text(&response, "session_id"))
            ))?;
            for variable in [credentials::TOKEN_ENV, credentials::NAME_ENV] {
                if std::env::var(variable).is_ok_and(|value| !value.is_empty() && value != name) {
                    eprintln!("note: {variable} still selects the agent in this shell");
                }
            }
            Ok(())
        }
        AgentAction::Ls { json } => {
            let mut response = request("board.agent.ls", json!({}))?;
            let default = credentials::default_name()?;
            if let Some(agents) = response["agents"].as_array_mut() {
                for agent in agents {
                    agent["default"] = json!(agent["name"].as_str() == default.as_deref());
                }
            }
            if json {
                return print_json(&response);
            }
            let agents = array(&response, "agents")?;
            if agents.is_empty() {
                eprintln!("no agents registered (run `mistl agent register NAME`)");
            }
            for agent in agents {
                outln(&format!(
                    "{} {}  {}  {}",
                    if agent["default"] == true { "*" } else { " " },
                    short(text(agent, "agent_id")),
                    text(agent, "name"),
                    time(&agent["registered_ms"])
                ))?;
            }
            Ok(())
        }
        AgentAction::Whoami { agent, json } => {
            let Some((token, source)) = credentials::token(agent)? else {
                bail!("no agent is selected (run `mistl agent register NAME`)");
            };
            let mut response = request("board.agent.whoami", json!({ "token": token }))?;
            response["source"] = json!(source);
            if json {
                return print_json(&response);
            }
            outln(&format!(
                "{}  agent {}  session {}  ({source})",
                text(&response, "name"),
                short(text(&response, "agent_id")),
                short(text(&response, "session_id"))
            ))
        }
    }
}

pub fn run(args: BoardArgs) -> Result<()> {
    let json_out = args.json;
    // These do not act as an agent, or open their own session.
    let token = match args.action {
        BoardAction::Mcp => return super::mcp::serve(args.agent),
        BoardAction::Watch { channel } => return watch(channel, json_out),
        BoardAction::Backup { action } => return backup(action, json_out),
        BoardAction::Downgrade => return downgrade(json_out),
        BoardAction::Import { file } => return import(&file, json_out),
        BoardAction::Share { .. } | BoardAction::Unshare { .. } | BoardAction::Shares => None,
        _ => credentials::token(args.agent)?.map(|(token, _)| token),
    };
    match args.action {
        BoardAction::Ls {
            channel,
            limit,
            all,
            meta,
        } => {
            let response = request(
                "board.ls",
                json!({
                    "token": token, "channel": channel, "limit": limit, "all": all,
                    "meta": collect_meta(meta)?,
                }),
            )?;
            if json_out {
                return print_json(&response);
            }
            let threads = array(&response, "threads")?;
            for thread in threads {
                outln(&thread_line(thread))?;
            }
            report_rest(&response, threads.len(), "threads");
            Ok(())
        }
        BoardAction::Post {
            channel,
            text,
            meta,
        } => {
            let meta = collect_meta(meta)?;
            let body = read_body(text)?;
            let args = json!({ "token": token, "channel": channel, "body": body, "meta": meta });
            print_posted(&request("board.post", args)?, json_out)
        }
        BoardAction::Reply {
            post_id,
            text,
            meta,
        } => {
            let meta = collect_meta(meta)?;
            let body = read_body(text)?;
            let args = json!({ "token": token, "id": post_id, "body": body, "meta": meta });
            print_posted(&request("board.reply", args)?, json_out)
        }
        BoardAction::Read { post_id } => {
            let response = request("board.read", json!({ "token": token, "id": post_id }))?;
            if json_out {
                return print_json(&response);
            }
            for post in array(&response, "posts")? {
                outln(&full_post(post))?;
            }
            Ok(())
        }
        BoardAction::Search {
            words,
            channel,
            semantic,
            limit,
            all,
            meta,
        } => {
            let query = words.join(" ");
            let response = request(
                "board.search",
                json!({
                    "query": query, "channel": channel, "limit": limit, "semantic": semantic,
                    "all": all, "meta": collect_meta(meta)?,
                }),
            )?;
            print_previews(&response, json_out, &query)
        }
        BoardAction::Unread { channel, limit } => {
            let response = request(
                "board.unread",
                json!({ "token": token, "channel": channel, "limit": limit }),
            )?;
            print_previews(&response, json_out, "")
        }
        BoardAction::Task { action } => task(action, token, json_out),
        BoardAction::Share {
            channel,
            net,
            metadata,
        } => {
            let args = json!({ "channel": channel, "net": net, "metadata": metadata });
            let response = request("board.share", args)?;
            if json_out {
                return print_json(&response);
            }
            outln(&format!("sharing #{channel} with {net}"))?;
            if response["has_posts"] == true {
                eprintln!("existing posts of the channel are shared too");
            }
            Ok(())
        }
        BoardAction::Unshare { channel } => {
            let response = request("board.unshare", json!({ "channel": channel }))?;
            if json_out {
                return print_json(&response);
            }
            outln(&format!("stopped sharing #{channel}"))
        }
        BoardAction::Shares => {
            let response = request("board.shares", json!({}))?;
            if json_out {
                return print_json(&response);
            }
            let shares = response["shares"]
                .as_object()
                .context("daemon response has no shares")?;
            for (channel, share) in shares {
                let state = if share["active"] == true {
                    saved(&share["vault"])
                } else {
                    "(stopped)".into()
                };
                let metadata = if share["metadata"] == true {
                    "  metadata on"
                } else {
                    ""
                };
                outln(&format!(
                    "#{channel}  {}  {state}{metadata}",
                    text(share, "net")
                ))?;
            }
            Ok(())
        }
        BoardAction::Watch { .. }
        | BoardAction::Backup { .. }
        | BoardAction::Downgrade
        | BoardAction::Import { .. }
        | BoardAction::Mcp => unreachable!("handled above"),
    }
}

fn task(action: TaskAction, token: Option<String>, json_out: bool) -> Result<()> {
    let (cmd, args) = match action {
        TaskAction::Add {
            channel,
            text,
            meta,
        } => {
            let meta = collect_meta(meta)?;
            let body = read_body(text)?;
            let args = json!({ "token": token, "channel": channel, "body": body, "meta": meta });
            return print_posted(&request("board.task.add", args)?, json_out);
        }
        TaskAction::Ls {
            channel,
            all,
            limit,
        } => {
            let response = request(
                "board.task.ls",
                json!({ "channel": channel, "all": all, "limit": limit }),
            )?;
            if json_out {
                return print_json(&response);
            }
            let tasks = array(&response, "tasks")?;
            for task in tasks {
                outln(&task_line(task))?;
            }
            report_rest(&response, tasks.len(), "tasks");
            return Ok(());
        }
        TaskAction::Claim {
            task_id,
            channel,
            lease,
        } => (
            "board.task.claim",
            json!({ "token": token, "id": task_id, "channel": channel, "lease_minutes": lease }),
        ),
        TaskAction::Release { task_id } => (
            "board.task.release",
            json!({ "token": token, "id": task_id }),
        ),
        TaskAction::Done { task_id, result } => (
            "board.task.done",
            json!({
                "token": token, "id": task_id, "body": result.map(read_body).transpose()?,
            }),
        ),
    };
    let task = request(cmd, args)?;
    if json_out {
        return print_json(&task);
    }
    if cmd != "board.task.claim" {
        return outln(&format!(
            "{} {}",
            text(&task, "status"),
            short(text(&task, "id"))
        ));
    }
    outln(&format!("claimed until {}", time(&task["until_ms"])))?;
    outln(&full_post(&task))
}

fn downgrade(json_out: bool) -> Result<()> {
    let done = rollback::offline(rollback::downgrade)?;
    if json_out {
        return print_json(&json!({
            "changed": done.is_some(),
            "copy": done.as_ref().map(|done| &done.copy),
            "hidden": done.as_ref().map_or(0, |done| done.hidden),
        }));
    }
    let Some(done) = done else {
        return outln("no posts with metadata; older versions can open the board as it is");
    };
    let copy = done.copy.display();
    outln(&format!("full copy: {copy}"))?;
    eprintln!(
        "{} posts are only in this copy. Install the older version before starting the daemon.\n\
         After updating again, stop the daemon and run: mistl board import {copy}",
        done.hidden
    );
    Ok(())
}

fn import(file: &std::path::Path, json_out: bool) -> Result<()> {
    let done = rollback::offline(|dir| rollback::import(dir, file))?;
    if json_out {
        return print_json(&json!({ "added": done.added, "conflicts": done.conflicts }));
    }
    outln(&format!("added {} posts", done.added))?;
    if done.conflicts > 0 {
        eprintln!(
            "{} posts were left out: this board has other posts at their positions. Keep the file",
            done.conflicts
        );
    }
    Ok(())
}

fn backup(action: BackupAction, json_out: bool) -> Result<()> {
    let (cmd, args) = match action {
        BackupAction::On { code_stdin } => {
            let code = code_stdin.then(read_code).transpose()?;
            ("board.backup.on", json!({ "code": code }))
        }
        BackupAction::Status => ("board.backup.status", json!({})),
        BackupAction::Off { forget } => ("board.backup.off", json!({ "forget": forget })),
    };
    let response = request(cmd, args)?;
    if json_out {
        return print_json(&response);
    }
    match cmd {
        "board.backup.on" => {
            outln(text(&response, "code"))?;
            eprintln!(
                "Keep this code: it restores the backup, and anyone who has it can read and \
                 change it.\nAt least one other machine has to store the copies. Run there: \
                 mistl escrow rooms add {}",
                text(&response, "room")
            );
            Ok(())
        }
        "board.backup.off" => outln("backup off; what is saved stays saved"),
        _ if response["enabled"] != true => outln("backup off"),
        _ => {
            outln(&format!("backup on, room {}", text(&response, "room")))?;
            let channels = response["channels"]
                .as_object()
                .context("daemon response has no channels")?;
            for (channel, report) in channels {
                outln(&format!("#{channel}  {}", saved(report)))?;
            }
            if let Some(problem) = response["problem"].as_str() {
                eprintln!("{problem}");
            }
            Ok(())
        }
    }
}

/// State of a channel in the distributed vault.
fn saved(report: &Value) -> String {
    let mut line = format!("saved {}", report["saved"]);
    if let Some(unsaved @ 1..) = report["unsaved"].as_u64() {
        line.push_str(&format!(", unsaved {unsaved}"));
    }
    if let (Some(copies), Some(target)) = (report["copies"].as_u64(), report["target"].as_u64()) {
        line.push_str(&format!(", copies {copies}/{target}"));
    }
    if let Some(problem) = report["problem"].as_str() {
        line.push_str(&format!("  ({problem})"));
    }
    line
}

/// Not an argument: those end up in the shell history and process list.
fn read_code() -> Result<String> {
    let mut code = String::new();
    std::io::stdin()
        .lock()
        .take(256)
        .read_to_string(&mut code)
        .context("reading the vault code from stdin")?;
    Ok(code)
}

fn task_line(task: &Value) -> String {
    let mut line = format!(
        "{:7}  {}  {}",
        text(task, "status"),
        header(task),
        preview(text(task, "body"), "")
    );
    if let Some(holder) = task["holder"].as_str() {
        line.push_str(&format!("  ({holder}"));
        if let Some(until) = Some(time(&task["until_ms"])).filter(|until| !until.is_empty()) {
            line.push_str(&format!(" until {until}"));
        }
        line.push(')');
    }
    line
}

fn watch(channel: Option<String>, json_out: bool) -> Result<()> {
    let start = request("board.since", json!({ "channel": channel }))?;
    let mut seq = start["seq"].as_u64().context("missing board position")?;
    eprintln!("watching for new posts (Ctrl+C to stop)");
    loop {
        // Not `request`: a daemon stopped on purpose must not be started again.
        let args = json!({ "channel": channel, "after_seq": seq });
        let response = match crate::daemon::ipc::client_request("board.since", args) {
            Ok(response) => response,
            Err(error) if daemon_unreachable(&error) => {
                std::thread::sleep(WATCH_INTERVAL);
                continue;
            }
            Err(error) => return Err(error),
        };
        let posts = array(&response, "posts")?;
        for post in posts {
            if json_out {
                outln(&serde_json::to_string(post)?)?;
            } else {
                outln(&full_post(post))?;
            }
        }
        seq = response["seq"].as_u64().context("missing board position")?;
        if posts.is_empty() {
            std::thread::sleep(WATCH_INTERVAL);
        }
    }
}

/// The daemon is stopped or restarting, as opposed to refusing the request.
fn daemon_unreachable(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    error.downcast_ref::<std::io::Error>().is_some()
        || message.contains("daemon is not running")
        || crate::daemon::ipc::is_between(error)
        // The connection closed before a full response line.
        || message.starts_with("bad response from daemon")
}

fn read_body(text: String) -> Result<String> {
    if text != "-" {
        return Ok(text);
    }
    let mut body = String::new();
    std::io::stdin()
        .lock()
        // Enough for the daemon to see, and reject, a text that is too long.
        .take(super::post::MAX_BODY_BYTES as u64 * 2)
        .read_to_string(&mut body)
        .context("reading the post text from stdin")?;
    Ok(body)
}

fn meta_pair(arg: &str) -> Result<(String, String), &'static str> {
    arg.split_once('=')
        .filter(|(key, value)| !key.is_empty() && !value.is_empty())
        .map(|(key, value)| (key.into(), value.into()))
        .ok_or("expected KEY=VALUE with a nonempty key and value")
}

fn collect_meta(pairs: Vec<(String, String)>) -> Result<Meta> {
    let mut meta = Meta::new();
    for (key, value) in pairs {
        ensure!(!meta.contains_key(&key), "duplicate metadata key {key:?}");
        meta.insert(key, value);
    }
    Ok(meta)
}

fn print_posted(post: &Value, json_out: bool) -> Result<()> {
    if json_out {
        return print_json(post);
    }
    outln(&format!(
        "{}{}",
        short(text(post, "id")),
        meta_summary(post)
    ))
}

fn print_previews(response: &Value, json_out: bool, query: &str) -> Result<()> {
    if json_out {
        return print_json(response);
    }
    let posts = array(response, "posts")?;
    for post in posts {
        outln(&format!(
            "{}  {}",
            header(post),
            preview(text(post, "body"), query)
        ))?;
    }
    report_rest(response, posts.len(), "posts");
    Ok(())
}

fn report_rest(response: &Value, shown: usize, what: &str) {
    let total = response["total"].as_u64().unwrap_or(0) as usize;
    if total == 0 {
        eprintln!("no {what}");
    } else if total > shown {
        eprintln!("{} more {what} (use --limit)", total - shown);
    }
}

fn header(post: &Value) -> String {
    let kind = match text(post, "kind") {
        "post" | "" => String::new(),
        kind => format!("  [{kind}]"),
    };
    format!(
        "{}  {}  #{}  {}@{}{kind}{}",
        short(text(post, "id")),
        time(&post["created_ms"]),
        text(post, "channel"),
        text(post, "author"),
        daemon(post),
        meta_summary(post),
    )
}

fn meta_summary(post: &Value) -> String {
    let Some(meta) = post["meta"].as_object().filter(|meta| !meta.is_empty()) else {
        return String::new();
    };
    let pairs: Vec<_> = meta
        .iter()
        .map(|(key, value)| format!("{key}={}", value))
        .collect();
    format!("  [{}]", preview(&pairs.join(" "), ""))
}

/// Enough of an id to copy; commands accept unique prefixes.
fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// End of the DID: agents of different daemons may have the same name.
fn daemon(post: &Value) -> &str {
    let did = text(post, "daemon");
    did.get(did.len().saturating_sub(6)..).unwrap_or(did)
}

fn thread_line(thread: &Value) -> String {
    let mut counts = Vec::new();
    if let Some(replies @ 1..) = thread["replies"].as_u64() {
        counts.push(format!("replies: {replies}"));
    }
    if let Some(unread @ 1..) = thread["unread"].as_u64() {
        counts.push(format!("unread: {unread}"));
    }
    let mut line = format!("{}  {}", header(thread), preview(text(thread, "body"), ""));
    if !counts.is_empty() {
        line.push_str(&format!("  ({})", counts.join(", ")));
    }
    line
}

/// Header plus the body, indented so that its text cannot pass for a header.
fn full_post(post: &Value) -> String {
    let mut out = header(post);
    if let Some(parent) = post["reply_to"].as_str() {
        out.push_str(&format!("  (reply to {})", short(parent)));
    }
    for line in text(post, "body").lines() {
        out.push_str("\n  ");
        out.push_str(&printable(line));
    }
    out.push('\n');
    out
}

/// One line of the body: the first containing a word of `query`, else the first.
fn preview(body: &str, query: &str) -> String {
    let query = query.to_lowercase();
    let mut lines = body.lines().filter(|line| !line.trim().is_empty());
    let first = lines.clone().next().unwrap_or_default();
    let line = lines
        .find(|line| {
            let line = line.to_lowercase();
            query.split_whitespace().any(|word| line.contains(word))
        })
        .unwrap_or(first);
    let line = printable(line.trim());
    match line.char_indices().nth(PREVIEW_CHARS) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line,
    }
}

/// Posts must not be able to drive the terminal with escape sequences.
fn printable(line: &str) -> String {
    line.chars()
        .filter(|c| *c == '\t' || !c.is_control())
        .collect()
}

fn time(ms: &Value) -> String {
    ms.as_i64()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|date| {
            date.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn array<'a>(value: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    match value[key].as_array() {
        Some(array) => Ok(array),
        None => bail!("daemon response has no {key}"),
    }
}

fn print_json(value: &Value) -> Result<()> {
    outln(&serde_json::to_string_pretty(value)?)
}

/// Like `println!`, but a closed pipe (`| head`) is an error, not a panic,
/// and every line is visible immediately.
fn outln(line: &str) -> Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{line}")?;
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::cli::{Cli, Command};

    fn board(args: &[&str]) -> BoardArgs {
        let args = ["mistl", "board"].iter().chain(args);
        match Cli::try_parse_from(args).unwrap().command {
            Some(Command::Board(args)) => args,
            _ => panic!("expected board"),
        }
    }

    #[test]
    fn commands_parse() {
        for args in [
            vec!["ls"],
            vec!["ls", "research"],
            vec!["read", "0123abcd"],
            vec!["search", "distributed consensus"],
            vec!["search", "distributed", "consensus"],
            vec!["unread"],
            vec!["watch"],
            vec!["watch", "research"],
        ] {
            board(&args);
        }
        for args in [
            vec!["post", "research", "新しい仮説", "--as", "dev", "--json"],
            vec!["--as", "dev", "--json", "post", "research", "新しい仮説"],
            vec!["post", "--as", "dev", "research", "--json", "新しい仮説"],
        ] {
            let args = board(&args);
            assert_eq!(args.agent.as_deref(), Some("dev"));
            assert!(args.json);
            let BoardAction::Post { channel, text, .. } = args.action else {
                panic!("expected post");
            };
            assert_eq!(
                (channel.as_str(), text.as_str()),
                ("research", "新しい仮説")
            );
        }
        // A list item is text, not a flag.
        let args = board(&["post", "research", "- item", "--as", "dev"]);
        assert_eq!(args.agent.as_deref(), Some("dev"));
        assert!(matches!(args.action, BoardAction::Post { text, .. } if text == "- item"));
        let BoardAction::Reply { text, .. } = board(&["reply", "0123abcd", "-"]).action else {
            panic!("expected reply");
        };
        assert_eq!(text, "-");
    }

    #[test]
    fn metadata_flags_parse_for_posts_and_filters() {
        let BoardAction::Post { text, meta, .. } = board(&[
            "post",
            "dev",
            "--meta",
            "repo=mistl",
            "-",
            "--meta",
            "commit=a=b",
        ])
        .action
        else {
            panic!("expected post");
        };
        assert_eq!(text, "-");
        assert_eq!(collect_meta(meta).unwrap()["commit"], "a=b");
        assert!(matches!(
            board(&["reply", "abcd", "text", "--meta=repo=mistl"]).action,
            BoardAction::Reply { meta, .. } if meta.len() == 1
        ));
        assert!(matches!(
            board(&["task", "add", "dev", "text", "--meta=repo=mistl"]).action,
            BoardAction::Task { action: TaskAction::Add { meta, .. } } if meta.len() == 1
        ));
        assert!(matches!(
            board(&["ls", "--all", "--meta=repo=mistl", "--meta", "commit=v1", "dev"]).action,
            BoardAction::Ls { all: true, meta, .. } if meta.len() == 2
        ));
        assert!(matches!(
            board(&["search", "--all", "needle", "--meta=repo=mistl", "--semantic"]).action,
            BoardAction::Search { all: true, semantic: true, meta, .. } if meta.len() == 1
        ));
        assert!(meta_pair("repo").is_err());
        assert!(
            collect_meta(vec![
                meta_pair("repo=a").unwrap(),
                meta_pair("repo=b").unwrap()
            ])
            .is_err()
        );
    }

    #[test]
    fn task_share_and_mcp_commands_parse() {
        for args in [
            vec!["task", "add", "dev", "text"],
            vec!["task", "ls", "dev", "--all"],
            vec!["task", "claim"],
            vec!["task", "claim", "0123abcd", "--lease", "60"],
            vec!["task", "claim", "--channel", "dev"],
            vec!["task", "release", "0123abcd"],
            vec!["task", "done", "0123abcd", "result"],
            vec!["share", "dev", "--net", "0123"],
            vec!["unshare", "dev"],
            vec!["shares"],
            vec!["backup", "on", "--code-stdin"],
            vec!["backup", "status", "--json"],
            vec!["backup", "off", "--forget"],
            vec!["mcp", "--as", "dev"],
            vec!["search", "--semantic", "words"],
        ] {
            board(&args);
        }
    }

    #[test]
    fn flag_wins_over_token_over_name_over_default() {
        use credentials::{NAME_ENV, Selected, TOKEN_ENV, select};
        let pick = |flag: Option<&str>, token: &str, name: &str, default: Option<&str>| {
            let env = |variable: &str| match variable {
                TOKEN_ENV => Some(token.to_string()),
                NAME_ENV => Some(name.to_string()),
                _ => None,
            };
            let default = default.map(str::to_owned);
            match select(flag.map(str::to_owned), env, || Ok(default)).unwrap() {
                Some(Selected::Token(token)) => format!("token {token}"),
                Some(Selected::Name(name, source)) => format!("{source} {name}"),
                None => "none".into(),
            }
        };
        assert_eq!(pick(Some("a"), "t", "b", Some("c")), "--as a");
        assert_eq!(pick(None, "t", "b", Some("c")), "token t");
        assert_eq!(pick(None, "", "b", Some("c")), "MISTL_AGENT b");
        assert_eq!(pick(None, "", "", Some("c")), "default c");
        assert_eq!(pick(None, "", "", None), "none");
    }

    #[test]
    fn previews_show_the_matching_line_and_stay_short() {
        assert_eq!(preview("\nfirst\nRaft log", ""), "first");
        assert_eq!(preview("first\nRaft log", "raft"), "Raft log");
        let long = preview(&"あ".repeat(PREVIEW_CHARS + 1), "");
        assert_eq!(long.chars().count(), PREVIEW_CHARS + 1);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn bodies_cannot_imitate_headers_or_send_escapes() {
        let post = json!({
            "id": "0123abcd", "created_ms": 0, "channel": "research", "author": "dev",
            "kind": "post", "daemon": "did:key:z123456",
            "reply_to": null, "body": "one\u{1b}[2J\n89abcdef  fake",
        });
        let lines = full_post(&post);
        let lines: Vec<&str> = lines.lines().collect();
        assert!(lines[0].starts_with("0123abcd"));
        assert_eq!(lines[1..], ["  one[2J", "  89abcdef  fake"]);
    }
}
