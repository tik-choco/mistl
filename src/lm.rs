//! `mistl lm`: connects the `mistlm` crate (local models) to this instance.
//!
//! `mistl lm serve` appears as an external application registration, so the
//! existing provider list, dashboard and OpenAI-compatible API pick it up. The
//! registration never names a room: sharing a model with peers stays a choice
//! the user makes in the AI settings.

use anyhow::{Context, Result, bail};
use mistlm::{Endpoint, Host, LmArgs};
use serde_json::{Value, json};
use std::{process::Command, time::Duration};

const OWNER: &str = "mistlm";

pub(crate) fn run(args: LmArgs) -> Result<()> {
    mistlm::run(args, &Instance)
}

struct Instance;

impl Host for Instance {
    fn relaunch(&self) -> Result<Command> {
        let exe = std::env::current_exe().context("finding the mistl executable")?;
        let mut command = Command::new(exe);
        crate::runtime::child_args(&mut command);
        Ok(command)
    }

    fn register(&self, endpoint: &Endpoint) -> Result<()> {
        crate::cli::request("ai.external.apply", registration(endpoint)).map(drop)
    }

    /// Does not start a daemon only to tell it that a model stopped.
    fn unregister(&self) -> Result<()> {
        match crate::daemon::ipc::client_request("ai.external.remove", json!({"owner": OWNER})) {
            Err(error) if error.to_string().contains("daemon is not running") => {
                if !crate::runtime::daemon_lock_free(Duration::ZERO)? {
                    bail!("the mistl daemon is starting or stopping; retry `mistl lm stop`");
                }
                crate::ai::external::Store::load(&crate::runtime::dirs(false)?)?
                    .remove(OWNER)
                    .map(drop)
            }
            result => result.map(drop),
        }
    }
}

fn registration(endpoint: &Endpoint) -> Value {
    json!({
        "owner": OWNER,
        "label": "mistl lm",
        "providers": [{
            "id": "local",
            "label": format!("{} (this PC)", endpoint.model),
            "base_url": endpoint.base_url,
            "api_key": endpoint.api_key,
            "enabled": true,
        }],
        "rooms": [],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_is_valid_and_shares_nothing() {
        let value = registration(&Endpoint {
            base_url: "http://127.0.0.1:20000/v1".into(),
            api_key: "dummy".into(),
            model: "qwen3:0.6b".into(),
        });
        let mut parsed: crate::ai::external::Registration = serde_json::from_value(value).unwrap();
        parsed.validate().unwrap();
        assert!(parsed.rooms.is_empty());
    }
}
