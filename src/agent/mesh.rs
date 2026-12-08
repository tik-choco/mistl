//! Built-in AgentNet tools and the local daemon IPC boundary.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::agentnet::{self, Execution, Publication};

use super::types::{FunctionSpec, ToolSpec};

const DISCOVER: &str = "mesh_discover";
const CALL: &str = "mesh_call";
const PUBLISH: &str = "mesh_publish";
const SUBSCRIBE: &str = "mesh_subscribe";

pub(super) fn is_name(name: &str) -> bool {
    matches!(name, DISCOVER | CALL | PUBLISH | SUBSCRIBE)
}

pub(super) fn specs() -> Vec<ToolSpec> {
    let string = json!({"type": "string"});
    let net = json!({"type": "string", "description": "Network ID. Defaults to global locally, or to the accepted task's network in a headless task."});
    let integer = |min, max| json!({"type":"integer", "minimum":min, "maximum":max});
    [
        (DISCOVER, "List cached signed peer cards in one network, optionally filtered by capability.",
         json!({"cap":string,"net":net}), json!([])),
        (CALL, "Request work from an AgentNet provider and return the result. Sends input to a peer.",
         json!({"cap":string,"input":{},"to":string,"timeout_secs":integer(1, agentnet::MAX_TIMEOUT_SECS),"net":net}),
         json!(["cap","input"])),
        (PUBLISH, "Publish data on an AgentNet topic.",
         json!({"topic":string,"data":{},"net":net}), json!(["topic","data"])),
        (SUBSCRIBE, "Subscribe to a topic and receive the next publication. Use a trailing /* for one level or /** for any descendant depth. Omit wait_secs to check immediately.",
         json!({"topic":string,"wait_secs":integer(0, agentnet::MAX_WAIT_SECS),"net":net}), json!(["topic"])),
    ]
    .into_iter()
    .map(|(name, description, properties, required)| ToolSpec {
        kind: "function",
        function: FunctionSpec {
            name: name.into(),
            description: description.into(),
            parameters: json!({
                "type":"object", "properties":properties, "required":required,
                "additionalProperties":false,
            }),
        },
    })
    .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DiscoverArgs {
    cap: Option<String>,
    net: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CallArgs {
    cap: String,
    input: Value,
    to: Option<String>,
    timeout_secs: Option<u64>,
    net: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PublishArgs {
    topic: String,
    data: Value,
    net: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SubscribeArgs {
    topic: String,
    #[serde(default)]
    wait_secs: u64,
    net: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Invocation {
    Discover(DiscoverArgs),
    Call(CallArgs),
    Publish(PublishArgs),
    Subscribe(SubscribeArgs),
}

impl Invocation {
    pub(super) fn parse(name: &str, value: Value) -> Result<Self> {
        let invocation = match name {
            DISCOVER => {
                let args: DiscoverArgs = serde_json::from_value(value)?;
                ensure!(
                    args.cap.as_deref().is_none_or(agentnet::valid_cap),
                    "invalid agentnet capability"
                );
                Self::Discover(args)
            }
            CALL => {
                let args: CallArgs = serde_json::from_value(value)?;
                ensure!(
                    agentnet::valid_cap(&args.cap),
                    "invalid agentnet capability"
                );
                ensure!(
                    args.input.to_string().len() <= agentnet::MAX_INPUT,
                    "agentnet input exceeds {} bytes",
                    agentnet::MAX_INPUT
                );
                if let Some(did) = &args.to {
                    crate::identity::pubkey_from_did(did).context("invalid provider DID")?;
                }
                ensure!(
                    args.timeout_secs
                        .is_none_or(|n| (1..=agentnet::MAX_TIMEOUT_SECS).contains(&n)),
                    "timeout_secs must be between 1 and {}",
                    agentnet::MAX_TIMEOUT_SECS
                );
                Self::Call(args)
            }
            PUBLISH => {
                let args: PublishArgs = serde_json::from_value(value)?;
                ensure!(agentnet::valid_topic(&args.topic), "invalid agentnet topic");
                Self::Publish(args)
            }
            SUBSCRIBE => {
                let args: SubscribeArgs = serde_json::from_value(value)?;
                ensure!(
                    agentnet::valid_subscription(&args.topic),
                    "invalid agentnet subscription"
                );
                ensure!(
                    args.wait_secs <= agentnet::MAX_WAIT_SECS,
                    "wait_secs must be at most {}",
                    agentnet::MAX_WAIT_SECS
                );
                Self::Subscribe(args)
            }
            _ => bail!("unknown mesh tool: {name}"),
        };
        ensure!(
            invocation.net().is_none_or(agentnet::valid_net),
            "invalid agentnet network ID"
        );
        Ok(invocation)
    }

    fn net(&self) -> Option<&str> {
        match self {
            Self::Discover(args) => args.net.as_deref(),
            Self::Call(args) => args.net.as_deref(),
            Self::Publish(args) => args.net.as_deref(),
            Self::Subscribe(args) => args.net.as_deref(),
        }
    }

    pub(super) fn arguments(&self) -> (&'static str, Value) {
        match self {
            Self::Discover(args) => (DISCOVER, json!(args)),
            Self::Call(args) => (CALL, json!(args)),
            Self::Publish(args) => (PUBLISH, json!(args)),
            Self::Subscribe(args) => (SUBSCRIBE, json!(args)),
        }
    }

    pub(super) fn outward(&self) -> bool {
        matches!(self, Self::Call(_) | Self::Publish(_))
    }

    pub(super) async fn run(
        &self,
        remote: Option<&Execution>,
        token: &CancellationToken,
    ) -> Result<String> {
        if let Some(task) = remote {
            ensure!(
                self.net().is_none_or(|net| net == task.network()),
                "remote task tools are scoped to their agentnet network"
            );
        }
        let result = match (self, remote) {
            (Self::Discover(args), Some(task)) => task.discover(args.cap.as_deref())?,
            (Self::Call(args), Some(task)) => {
                task.delegate(
                    &args.cap,
                    args.input.clone(),
                    args.to.as_deref(),
                    args.timeout_secs,
                )
                .await?
            }
            (Self::Publish(args), Some(task)) => {
                task.publish(Publication {
                    topic: args.topic.clone(),
                    data: args.data.clone(),
                })
                .await?;
                json!({"ok": true})
            }
            (Self::Subscribe(args), Some(task)) => {
                task.subscribe(&args.topic, args.wait_secs).await?
            }
            (Self::Discover(args), None) => request(
                "agentnet.peers",
                json!({"cap": args.cap, "net": args.net.as_deref().unwrap_or(agentnet::GLOBAL)}),
                token,
            )
            .await?
            .get("peers")
            .context("agentnet response is missing peers")?
            .clone(),
            (Self::Call(args), None) => request(
                "agentnet.call",
                json!({
                    "cap": args.cap, "input": args.input, "to": args.to,
                    "timeout": args.timeout_secs.unwrap_or(agentnet::DEFAULT_TIMEOUT_SECS),
                    "net": args.net,
                }),
                token,
            )
            .await?
            .get("output")
            .context("agentnet response is missing output")?
            .clone(),
            (Self::Publish(args), None) => request("agentnet.publish", json!(args), token).await?,
            (Self::Subscribe(args), None) => {
                request(
                    "agentnet.subscribe",
                    json!({"topic": args.topic, "net": args.net}),
                    token,
                )
                .await?;
                request("agentnet.poll", json!(args), token)
                    .await?
                    .get("publication")
                    .context("agentnet response is missing publication")?
                    .clone()
            }
        };
        Ok(match result {
            Value::String(text) => text,
            value => value.to_string(),
        })
    }
}

pub(super) async fn available(token: &CancellationToken) -> bool {
    request("agentnet.status", json!({}), token)
        .await
        .is_ok_and(|v| v["enabled"] == true && v["active"] == true)
}

async fn request(cmd: &'static str, args: Value, token: &CancellationToken) -> Result<Value> {
    tokio::select! {
        biased;
        _ = token.cancelled() => bail!("cancelled"),
        reply = crate::daemon::ipc::agentnet_request(cmd, args) => reply,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::tools;

    #[test]
    fn mesh_arguments_accept_the_documented_shapes() {
        let did = crate::identity::did_for_seed(4);
        let net = "a".repeat(32);
        for (name, args) in [
            (DISCOVER, json!({})),
            (DISCOVER, json!({"cap":"translate"})),
            (
                CALL,
                json!({"cap":"translate","input":{"question":"hello"}}),
            ),
            (
                CALL,
                json!({"cap":"translate","input":null,"to":did,"timeout_secs":60}),
            ),
            (PUBLISH, json!({"topic":"news/ja","data":null})),
            (SUBSCRIBE, json!({"topic":"news/ja"})),
            (SUBSCRIBE, json!({"topic":"news/ja","wait_secs":30})),
            (DISCOVER, json!({"net":net})),
            (CALL, json!({"cap":"translate","input":"hello","net":net})),
            (PUBLISH, json!({"topic":"news/ja","data":null,"net":net})),
            (SUBSCRIBE, json!({"topic":"news/ja","net":net})),
        ] {
            let inv = tools::parse_call(name, &args.to_string()).unwrap();
            assert!(matches!(inv, tools::Invocation::Mesh(_)));
            let (fence, rendered) = tools::prompt_render(&inv);
            let calls =
                crate::agent::prompt::parse_prompt_calls(&format!("```{fence}\n{rendered}\n```"));
            assert_eq!(calls.len(), 1);
            let call = &calls[0].function;
            assert_eq!(tools::parse_call(&call.name, &call.arguments).unwrap(), inv);
        }
    }

    #[test]
    fn mesh_arguments_reject_missing_extra_wrong_type_and_out_of_bounds_values() {
        for (name, args) in [
            (DISCOVER, json!([])),
            (DISCOVER, json!({"cap":3})),
            (DISCOVER, json!({"net":"private"})),
            (DISCOVER, json!({"cap":" "})),
            (DISCOVER, json!({"cap":"a".repeat(129)})),
            (CALL, json!({"cap":"echo"})),
            (
                CALL,
                json!({"cap":"echo","input":"x".repeat(agentnet::MAX_INPUT)}),
            ),
            (CALL, json!({"cap":"echo","input":0,"to":"*"})),
            (CALL, json!({"cap":"echo","input":0,"timeout_secs":0})),
            (CALL, json!({"cap":"echo","input":0,"timeout_secs":61})),
            (CALL, json!({"cap":"echo","input":0,"timeout_secs":1.5})),
            (CALL, json!({"cap":"echo","input":0,"hop":99})),
            (PUBLISH, json!({"topic":"news/ja"})),
            (PUBLISH, json!({"topic":" ","data":1})),
            (PUBLISH, json!({"topic":"x".repeat(129),"data":1})),
            (SUBSCRIBE, json!({})),
            (SUBSCRIBE, json!({"topic":"news/ja","wait_secs":-1})),
            (SUBSCRIBE, json!({"topic":"news/ja","wait_secs":31})),
            (SUBSCRIBE, json!({"topic":"news/ja","wait_secs":"2"})),
        ] {
            assert!(
                tools::parse_call(name, &args.to_string()).is_err(),
                "{name}"
            );
        }
    }
}
