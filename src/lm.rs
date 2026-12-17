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

/// Whether `provider` is the engine `mistl lm serve` runs on this machine.
pub(crate) fn is_local_engine(provider: &crate::config::AiProviderConfig) -> bool {
    provider
        .id
        .strip_prefix("ext:")
        .and_then(|id| id.split_once(':'))
        .is_some_and(|(owner, _)| owner == OWNER)
        && reqwest::Url::parse(&provider.base_url).is_ok_and(|url| {
            // A literal address: a name could resolve to another machine.
            url.scheme() == "http"
                && match url.host() {
                    Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                    Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                    _ => false,
                }
        })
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
        crate::cli::request("ai.external.apply", registration(endpoint))?;
        // Fill the model list now, so the first request already finds it. The
        // registration stands either way; the daemon also looks by itself.
        let _ = crate::cli::request(
            "ai.upstream_models",
            json!({"provider_id": format!("ext:{OWNER}:local")}),
        );
        Ok(())
    }

    /// Does not start a daemon only to tell it that a model stopped.
    fn unregister(&self) -> Result<()> {
        match crate::daemon::ipc::client_request("ai.external.remove", json!({"owner": OWNER})) {
            Err(error) if crate::daemon::ipc::is_between(&error) => {
                bail!("the mistl daemon is starting or stopping; retry `mistl lm stop`")
            }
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

    #[test]
    fn only_the_registered_loopback_engine_counts_as_local() {
        for (id, url, local) in [
            ("ext:mistlm:local", "http://127.0.0.1:20000/v1", true),
            ("ext:mistlm:local", "http://[::1]:20000/v1", true),
            ("ext:mistlm:local", "http://192.0.2.1:20000/v1", false),
            ("ext:mistlm:local", "http://localhost:20000/v1", false),
            ("ext:mistlm:local", "https://example.com/v1", false),
            ("ext:mistlm:room:a", "mist-network://a", false),
            ("ext:mistlm-x:local", "http://127.0.0.1:20000/v1", false),
            ("ext:other:local", "http://127.0.0.1:20000/v1", false),
            ("mistlm", "http://127.0.0.1:20000/v1", false),
        ] {
            let provider = crate::config::AiProviderConfig {
                id: id.into(),
                base_url: url.into(),
                ..Default::default()
            };
            assert_eq!(is_local_engine(&provider), local, "{id} {url}");
        }
    }
}
