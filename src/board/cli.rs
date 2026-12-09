//! `mistl board` and the agents behind it (`mistl agent register|ls|whoami`).

use std::io::{Read, Write};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use serde_json::{Value, json};

use super::credentials;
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
        #[arg(long, default_value_t = super::DEFAULT_LIMIT)]
        limit: usize,
    },
    /// Start a thread in a channel (a new channel is created by its first post)
    Post {
        channel: String,
        /// Text, or - to read it from stdin
        #[arg(allow_hyphen_values = true)]
        text: String,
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
    /// Sync a channel, including its existing posts, with the members of a
    /// private AgentNet network who share the same channel
    Share {
        channel: String,
        /// Network id (see `mistl agentnet net list`)
        #[arg(long)]
        net: String,
    },
    /// Stop syncing a channel; posts already sent stay with the other members
    Unshare { channel: String },
    /// List channels shared with a network
    Shares,
    /// Keep the whole board in your personal distributed vault and restore it
    /// from there
    Vault {
        #[command(subcommand)]
        action: VaultAction,
    },
    /// Serve the board to an MCP client over stdio
    Mcp,
}

#[derive(Subcommand)]
enum VaultAction {
    /// Start saving to the vault and restoring from it
    On {
        /// Create a vault and print its code
        #[arg(long, conflicts_with = "code_stdin")]
        new: bool,
        /// Read the code of your existing vault (tcv1-…) from stdin
        #[arg(long)]
        code_stdin: bool,
        /// Room of the vault's providers (default: derived from the code, as
        /// in the browser apps)
        #[arg(long)]
        room: Option<String>,
    },
    /// Show whether all posts are saved, and in how many copies
    Status,
    /// Sync with the vault now
    Sync {
        /// Start a new index if the vault has none or it is lost
        #[arg(long)]
        rebuild: bool,
    },
    /// Show the vault's code; anyone who has it can read and change the vault
    Code,
    /// Stop using the vault; what it holds stays there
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
        BoardAction::Vault { action } => return vault(action, json_out),
        BoardAction::Share { .. } | BoardAction::Unshare { .. } | BoardAction::Shares => None,
        _ => credentials::token(args.agent)?.map(|(token, _)| token),
    };
    match args.action {
        BoardAction::Ls { channel, limit } => {
            let response = request(
                "board.ls",
                json!({ "token": token, "channel": channel, "limit": limit }),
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
        BoardAction::Post { channel, text } => {
            let body = read_body(text)?;
            let args = json!({ "token": token, "channel": channel, "body": body });
            print_posted(&request("board.post", args)?, json_out)
        }
        BoardAction::Reply { post_id, text } => {
            let body = read_body(text)?;
            let args = json!({ "token": token, "id": post_id, "body": body });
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
        } => {
            let query = words.join(" ");
            let response = request(
                "board.search",
                json!({
                    "query": query, "channel": channel, "limit": limit, "semantic": semantic,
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
        BoardAction::Share { channel, net } => {
            let response = request("board.share", json!({ "channel": channel, "net": net }))?;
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
                    ""
                } else {
                    "  (stopped)"
                };
                outln(&format!("#{channel}  {}{state}", text(share, "net")))?;
            }
            Ok(())
        }
        BoardAction::Watch { .. } | BoardAction::Vault { .. } | BoardAction::Mcp => {
            unreachable!("handled above")
        }
    }
}

fn task(action: TaskAction, token: Option<String>, json_out: bool) -> Result<()> {
    let (cmd, args) = match action {
        TaskAction::Add { channel, text } => {
            let body = read_body(text)?;
            let args = json!({ "token": token, "channel": channel, "body": body });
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

fn vault(action: VaultAction, json_out: bool) -> Result<()> {
    let (cmd, args) = match action {
        VaultAction::On {
            new,
            code_stdin,
            room,
        } => {
            let code = code_stdin.then(read_code).transpose()?;
            (
                "board.vault.on",
                json!({ "new": new, "code": code, "room": room }),
            )
        }
        VaultAction::Status => ("board.vault.status", json!({})),
        VaultAction::Sync { rebuild } => ("board.vault.sync", json!({ "rebuild": rebuild })),
        VaultAction::Code => ("board.vault.code", json!({})),
        VaultAction::Off { forget } => ("board.vault.off", json!({ "forget": forget })),
    };
    let response = request(cmd, args)?;
    if json_out {
        return print_json(&response);
    }
    match cmd {
        "board.vault.on" => {
            if let Some(code) = response["code"].as_str() {
                outln(code)?;
                eprintln!(
                    "Keep this code. It is the only way to restore the board, and anyone who has \
                     it can read and change the vault."
                );
            }
            let room = text(&response, "room");
            eprintln!(
                "vault room: {room}\nFor copies on other machines, run there: \
                 mistl escrow rooms add {room}"
            );
            if response["restarting"] == true {
                eprintln!("the daemon restarts to open the room");
            }
            Ok(())
        }
        "board.vault.code" => outln(text(&response, "code")),
        "board.vault.off" => outln("vault off; its posts stay in the vault"),
        "board.vault.sync" => vault_report(&response),
        _ if response["enabled"] != true => outln("vault off"),
        _ => {
            outln(&format!("room         {}", text(&response, "room")))?;
            match time(&response["checked_ms"]) {
                checked if checked.is_empty() => outln("not checked yet")?,
                checked => outln(&format!("checked      {checked}"))?,
            }
            if let (Some(copies), Some(target)) =
                (response["copies"].as_u64(), response["target"].as_u64())
            {
                outln(&format!("copies       {copies} of {target}"))?;
                if target < 2 {
                    eprintln!(
                        "only this machine holds the vault; add its room on another one: \
                         mistl escrow rooms add {}",
                        text(&response, "room")
                    );
                }
            }
            if !response["last"].is_null() {
                vault_report(&response["last"])?;
            }
            if let Some(error) = response["error"].as_str() {
                eprintln!("last sync failed: {error}");
            }
            Ok(())
        }
    }
}

fn vault_report(report: &Value) -> Result<()> {
    for name in ["saved", "unsaved", "restored", "unavailable"] {
        outln(&format!("{name:12} {}", report[name]))?;
    }
    for channel in array(report, "conflicts")? {
        eprintln!(
            "#{} is left out: the vault and this daemon have different posts and networks for it \
             (see `mistl board shares`)",
            channel.as_str().unwrap_or_default()
        );
    }
    if let Some(problem) = report["problem"].as_str() {
        eprintln!("{problem}");
    }
    Ok(())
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

fn print_posted(post: &Value, json_out: bool) -> Result<()> {
    if json_out {
        return print_json(post);
    }
    outln(short(text(post, "id")))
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
        "{}  {}  #{}  {}@{}{kind}",
        short(text(post, "id")),
        time(&post["created_ms"]),
        text(post, "channel"),
        text(post, "author"),
        daemon(post)
    )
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
            let BoardAction::Post { channel, text } = args.action else {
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
            vec!["vault", "on", "--new"],
            vec!["vault", "on", "--code-stdin", "--room", "my-room"],
            vec!["vault", "status", "--json"],
            vec!["vault", "sync", "--rebuild"],
            vec!["vault", "off", "--forget"],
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
