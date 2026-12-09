//! Keys and sessions of the agents registered from this account, so that the
//! CLI can act as them. The daemon only keeps hashes.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::cli::request;

pub(super) const TOKEN_ENV: &str = "MISTL_AGENT_TOKEN";
pub(super) const NAME_ENV: &str = "MISTL_AGENT";
const DIR: &str = "agent-credentials";
const DEFAULT: &str = "default.json";

#[derive(Clone, Default, Deserialize, Serialize)]
struct Saved {
    name: String,
    key: String,
    #[serde(default)]
    token: String,
}

#[derive(Default, Deserialize, Serialize)]
struct DefaultAgent {
    name: String,
}

fn dir() -> Result<PathBuf> {
    Ok(crate::config::data_dir()?.join(DIR))
}

/// Names may differ only in case, which not every file system can.
fn file(name: &str) -> String {
    format!("{}.json", hex::encode(&Sha256::digest(name)[..16]))
}

fn load(name: &str) -> Result<Saved> {
    crate::statefile::read(&dir()?, &file(name))
}

fn save(saved: &Saved) -> Result<()> {
    crate::statefile::write_private(&dir()?.join(file(&saved.name)), &serde_json::to_vec(saved)?)
}

pub(super) fn default_name() -> Result<Option<String>> {
    let saved: DefaultAgent = crate::statefile::read(&dir()?, DEFAULT)?;
    Ok(Some(saved.name).filter(|name| !name.is_empty()))
}

/// Register `name` or open another session for it. The answer holds the
/// session's `token`.
pub(super) fn open_session(name: &str) -> Result<Value> {
    let mut saved = load(name)?;
    let fresh = saved.key.is_empty();
    if fresh {
        // Saved first: a name whose key is lost can never be used again.
        saved = Saved {
            name: name.into(),
            key: hex::encode(rand::random::<[u8; 32]>()),
            token: String::new(),
        };
        save(&saved)?;
    }
    let result = request(
        "board.agent.register",
        json!({ "name": name, "key": saved.key }),
    );
    if result.is_err() && fresh && load(name).is_ok_and(|now| now.key == saved.key) {
        let _ = std::fs::remove_file(dir()?.join(file(name)));
    }
    result
}

/// [`open_session`], and make it what the CLI uses for this name and when no
/// name is given.
pub(super) fn register(name: &str) -> Result<Value> {
    let response = open_session(name)?;
    let mut saved = load(name)?;
    saved.token = response["token"]
        .as_str()
        .context("daemon response has no token")?
        .into();
    save(&saved)?;
    let default = serde_json::to_vec(&DefaultAgent { name: name.into() })?;
    crate::statefile::write_private(&dir()?.join(DEFAULT), &default)?;
    Ok(response)
}

pub(super) enum Selected {
    Token(String),
    Name(String, &'static str),
}

/// `--as`, then the environment, then the agent registered last.
pub(super) fn select(
    flag: Option<String>,
    env: impl Fn(&str) -> Option<String>,
    default: impl FnOnce() -> Result<Option<String>>,
) -> Result<Option<Selected>> {
    let env = |name| env(name).filter(|value| !value.is_empty());
    Ok(if let Some(name) = flag {
        Some(Selected::Name(name, "--as"))
    } else if let Some(token) = env(TOKEN_ENV) {
        Some(Selected::Token(token))
    } else if let Some(name) = env(NAME_ENV) {
        Some(Selected::Name(name, NAME_ENV))
    } else {
        default()?.map(|name| Selected::Name(name, "default"))
    })
}

pub(super) fn selected(flag: Option<String>) -> Result<Option<Selected>> {
    select(flag, |name| std::env::var(name).ok(), default_name)
}

/// Session token of the acting agent and what selected it.
pub(super) fn token(flag: Option<String>) -> Result<Option<(String, &'static str)>> {
    match selected(flag)? {
        None => Ok(None),
        Some(Selected::Token(token)) => Ok(Some((token, TOKEN_ENV))),
        Some(Selected::Name(name, source)) => {
            let saved = load(&name)?;
            if saved.token.is_empty() {
                bail!("agent {name:?} is not registered here (run `mistl agent register NAME`)");
            }
            Ok(Some((saved.token, source)))
        }
    }
}
