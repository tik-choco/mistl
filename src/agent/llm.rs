//! Adapter from agent history to mistl's shared OpenAI-compatible client.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::agent::config::Config;
use crate::agent::types::{AssistantTurn, Message, Role, ToolSpec};
use crate::ai::openai::{self, ChatOutput, ToolOptions, UpstreamConfig, UpstreamHttpError};
use crate::ai::protocol::ChatMessage;

pub fn is_tools_unsupported(err: &anyhow::Error) -> bool {
    err.is::<crate::ai::ToolsUnsupported>()
        || err
            .downcast_ref::<UpstreamHttpError>()
            .is_some_and(|e| e.status == 400 && e.detail.contains("tools_unsupported"))
}

pub fn is_connection_error(err: &anyhow::Error) -> bool {
    use std::io::{Error, ErrorKind};

    let Some(request) = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<reqwest::Error>())
    else {
        return false;
    };
    request.is_connect()
        || (request.is_request()
            && err
                .chain()
                .filter_map(|cause| cause.downcast_ref::<Error>())
                .any(|io| {
                    matches!(
                        io.kind(),
                        ErrorKind::ConnectionRefused
                            | ErrorKind::ConnectionReset
                            | ErrorKind::ConnectionAborted
                    )
                }))
}

pub struct LlmClient {
    upstream: UpstreamConfig,
    tool_effort_fallbacks: Mutex<HashMap<Option<String>, EffortFallback>>,
}

/// Completion seam for isolated sessions. Their owner polls the request
/// directly, so dropping a session also drops the in-flight completion.
#[async_trait]
pub(crate) trait Model: Send + Sync {
    async fn complete(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<AssistantTurn>;
}

pub(crate) struct DaemonModel(pub Arc<crate::daemon::AppState>);

#[async_trait]
impl Model for DaemonModel {
    async fn complete(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<AssistantTurn> {
        let (messages, tools) = model_inputs(messages, tools)?;
        assistant_turn(crate::ai::complete_agent(&self.0, messages, tools).await?)
    }
}

fn model_inputs(
    messages: &[Message],
    tools: &[ToolSpec],
) -> Result<(Vec<ChatMessage>, ToolOptions)> {
    let messages = messages.iter().map(chat_message).collect::<Result<_>>()?;
    let options = ToolOptions {
        tools: if tools.is_empty() {
            None
        } else {
            Some(serde_json::to_value(tools)?)
        },
        ..Default::default()
    };
    Ok((messages, options))
}

fn assistant_turn(output: ChatOutput) -> Result<AssistantTurn> {
    Ok(AssistantTurn {
        content: output.content,
        tool_calls: output
            .tool_calls
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| anyhow!("invalid tool calls from mistl's AI API: {e}"))?
            .unwrap_or_default(),
    })
}

/// What to send instead of a rejected `reasoning_effort`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum EffortFallback {
    /// Leave the hint out of the request.
    Omit,
    /// Send this value explicitly. An unset hint inherits mistl's daemon
    /// default, which only an explicit value can override.
    Use(String),
}

impl EffortFallback {
    fn apply(&self, upstream: &mut UpstreamConfig) {
        upstream.reasoning_effort = match self {
            Self::Omit => None,
            Self::Use(value) => Some(value.clone()),
        };
    }
}

/// Known effort values, weakest first. Used to pick the closest value a model
/// accepts. This is the single place that orders effort levels.
const EFFORT_SCALE: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Weakest real reasoning level, used when "none" is refused and the error
/// does not say what is accepted.
const LOWEST_REASONING_EFFORT: &str = "low";

fn effort_rank(value: &str) -> Option<usize> {
    EFFORT_SCALE.iter().position(|known| *known == value)
}

/// Reads the values from a "Supported values are: 'a', 'b', and 'c'" tail.
fn supported_efforts(message: &str) -> Vec<String> {
    let Some(start) = message.find("supported values") else {
        return Vec::new();
    };
    let mut values = Vec::new();
    let mut quote: Option<char> = None;
    let mut text = String::new();
    for ch in message[start..].chars() {
        match quote {
            Some(open) if ch == open => {
                let valid = !text.is_empty()
                    && text
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                if valid && !values.contains(&text) {
                    values.push(text.clone());
                }
                text.clear();
                quote = None;
            }
            Some(_) => text.push(ch),
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None => {}
        }
    }
    values
}

/// Picks the accepted value closest to `effort` (the weakest when `effort` is
/// unset or unknown; ties go to the weaker value).
fn closest_supported(supported: &[String], effort: Option<&str>) -> Option<String> {
    let mut ranked: Vec<(usize, &String)> = supported
        .iter()
        .filter_map(|value| Some((effort_rank(value)?, value)))
        .collect();
    ranked.sort();
    let target = effort.and_then(effort_rank);
    let picked = match target {
        Some(target) => ranked.iter().min_by_key(|(rank, _)| rank.abs_diff(target)),
        None => ranked.first(),
    };
    picked
        .map(|(_, value)| (*value).clone())
        .or_else(|| supported.first().cloned())
}

/// Whether the message names "none" as a value, and whether it refuses it
/// ("does not support 'none'") rather than asking for it ("set it to 'none'").
fn none_mentions(message: &str) -> (bool, bool) {
    const NAMES: [&str; 4] = ["'none'", "\"none\"", "to none", "=none"];
    const REFUSALS: [&str; 8] = [
        "not support",
        "unsupported",
        "not allow",
        "not accept",
        "not valid",
        "not a valid",
        "invalid",
        "cannot be",
    ];
    let mut mentioned = false;
    let mut refused = false;
    for name in NAMES {
        for (index, _) in message.match_indices(name) {
            mentioned = true;
            let before: String = message[..index].chars().rev().take(40).collect();
            let before: String = before.chars().rev().collect();
            refused |= REFUSALS.iter().any(|phrase| before.contains(phrase));
        }
    }
    (mentioned, refused)
}

/// Decides how to retry after the upstream rejected `reasoning_effort`.
/// `effort` is what was sent: unset (daemon default applies), "none", or a
/// level. Returns `None` when a retry cannot help.
fn reasoning_effort_fallback(err: &anyhow::Error, effort: Option<&str>) -> Option<EffortFallback> {
    let error = err.downcast_ref::<UpstreamHttpError>()?;
    if error.status != 400 {
        return None;
    }
    let parsed = serde_json::from_str::<serde_json::Value>(&error.detail).ok();
    // The shared client may truncate the error body, leaving incomplete JSON.
    let message = parsed
        .as_ref()
        .and_then(|body| body.pointer("/error/message"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or(&error.detail)
        .to_ascii_lowercase();
    let param = parsed
        .as_ref()
        .and_then(|body| body.pointer("/error/param"))
        .and_then(serde_json::Value::as_str);
    if param != Some("reasoning_effort") && !message.contains("reasoning_effort") {
        return None;
    }
    // "X is unsupported, use one of Y": trust the list the upstream gave.
    let supported = supported_efforts(&message);
    if !supported.is_empty() {
        let picked = closest_supported(&supported, effort)?;
        // Already an accepted value: another attempt would fail the same way.
        return (Some(picked.as_str()) != effort).then_some(EffortFallback::Use(picked));
    }
    let (mentions_none, refuses_none) = none_mentions(&message);
    if refuses_none {
        // "none" is not accepted and no list says what is. An unset hint may be
        // the daemon default, which only an explicit value overrides.
        return Some(match effort {
            None | Some("none") => EffortFallback::Use(LOWEST_REASONING_EFFORT.into()),
            Some(_) => EffortFallback::Omit,
        });
    }
    if mentions_none {
        // Providers that require "none" when function tools are used.
        return (effort != Some("none")).then(|| EffortFallback::Use("none".into()));
    }
    // An omitted hint can inherit mistl's daemon default; turn it off.
    Some(match effort {
        None => EffortFallback::Use("none".into()),
        Some(_) => EffortFallback::Omit,
    })
}

impl LlmClient {
    pub fn new(cfg: &Config) -> Self {
        Self {
            upstream: UpstreamConfig {
                base_url: String::new(),
                api_key: String::new(),
                // The local API treats an empty model as mistl's default.
                model: Some(cfg.model.clone()),
                reasoning_effort: cfg.reasoning_effort.clone(),
            },
            tool_effort_fallbacks: Mutex::new(HashMap::new()),
        }
    }

    pub fn set_base_url(&mut self, url: String) {
        self.upstream.base_url = url.trim_end_matches('/').to_string();
    }

    pub fn set_model(&mut self, model: String) {
        self.upstream.model = Some(model);
    }

    pub fn set_reasoning_effort(&mut self, effort: Option<String>) {
        self.upstream.reasoning_effort = effort;
    }

    fn upstream(&self) -> Result<&UpstreamConfig> {
        if self.upstream.base_url.is_empty() {
            bail!("mistl's local AI API is not initialized");
        }
        Ok(&self.upstream)
    }

    pub async fn list_models(&self, cancel: &CancellationToken) -> Result<Vec<String>> {
        let upstream = self.upstream()?;
        let mut models = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("cancelled"),
            result = openai::fetch_models(upstream) => result?,
        };
        models.sort();
        models.dedup();
        Ok(models)
    }

    pub async fn complete(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: &mut (dyn FnMut(&str) + Send),
        cancel: &CancellationToken,
    ) -> Result<AssistantTurn> {
        let mut upstream = self.upstream()?.clone();
        let (messages, options) = model_inputs(messages, tools)?;
        let fallback = if options.tools.is_some() {
            self.tool_effort_fallbacks
                .lock()
                .expect("agent tool effort lock")
                .get(&upstream.model)
                .cloned()
        } else {
            None
        };
        if let Some(fallback) = &fallback {
            fallback.apply(&mut upstream);
        }
        let result = Self::request(&upstream, &messages, &options, on_delta, cancel).await;
        let output = if options.tools.is_some()
            && fallback.is_none()
            && let Err(error) = &result
            && let Some(fallback) =
                reasoning_effort_fallback(error, upstream.reasoning_effort.as_deref())
        {
            let model = upstream.model.clone();
            fallback.apply(&mut upstream);
            // One retry. Remember the fallback only once it has worked, so a
            // failed retry does not change later requests for this model.
            let output = Self::request(&upstream, &messages, &options, on_delta, cancel).await?;
            self.tool_effort_fallbacks
                .lock()
                .expect("agent tool effort lock")
                .insert(model, fallback);
            output
        } else {
            result?
        };
        assistant_turn(output)
    }

    async fn request(
        upstream: &UpstreamConfig,
        messages: &[ChatMessage],
        options: &ToolOptions,
        on_delta: &mut (dyn FnMut(&str) + Send),
        cancel: &CancellationToken,
    ) -> Result<ChatOutput> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let request =
            openai::stream_chat_completion_tools(upstream, messages, None, options, Some(tx));
        tokio::pin!(request);
        let mut deltas_open = true;
        let result = loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("cancelled"),
                delta = rx.recv(), if deltas_open => match delta {
                    Some(delta) => on_delta(&delta),
                    None => deltas_open = false,
                },
                result = &mut request => break result,
            }
        };
        // A completion can finish in the same poll that emits its last delta.
        while let Ok(delta) = rx.try_recv() {
            on_delta(&delta);
        }
        result
    }
}

fn chat_message(message: &Message) -> Result<ChatMessage> {
    Ok(ChatMessage {
        role: match message.role {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
        .into(),
        content: message.content.clone().unwrap_or_default(),
        tool_calls: if message.tool_calls.is_empty() {
            None
        } else {
            Some(serde_json::to_value(&message.tool_calls)?)
        },
        tool_call_id: message.tool_call_id.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::types::{FunctionCall, FunctionSpec, ToolCall};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn connection_error_requires_a_transport_failure() {
        // Bound but not listening: connections are refused, and no parallel
        // test can take the port while the socket is held.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let address = socket.local_addr().unwrap();
        let error = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(format!("http://{address}/v1/chat/completions"))
            .send()
            .await
            .unwrap_err();
        drop(socket);
        assert!(is_connection_error(
            &anyhow::Error::new(error).context("request failed")
        ));
        for status in [400, 503] {
            let error = anyhow::Error::new(UpstreamHttpError {
                label: "LLM API",
                status,
                detail: "connection refused".into(),
            });
            assert!(!is_connection_error(&error));
        }
        assert!(!is_connection_error(&anyhow!("connection reset")));
    }

    async fn endpoint(body: Value) -> (String, tokio::task::JoinHandle<(String, Value)>) {
        let (url, requests) = endpoints(vec![("200 OK", body)]).await;
        (
            url,
            tokio::spawn(async move { requests.await.unwrap().pop().unwrap() }),
        )
    }

    async fn endpoints(
        replies: Vec<(&'static str, Value)>,
    ) -> (String, tokio::task::JoinHandle<Vec<(String, Value)>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in replies {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let request_line = line.trim().to_string();
                let mut length = 0;
                loop {
                    line.clear();
                    stream.read_line(&mut line).await.unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse::<usize>().unwrap();
                    }
                }
                assert!(length < 64 * 1024);
                let mut request = vec![0; length];
                stream.read_exact(&mut request).await.unwrap();
                let request = if request.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&request).unwrap()
                };
                let body = body.to_string();
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                );
                stream
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
                requests.push((request_line, request));
            }
            requests
        });
        (url, task)
    }

    fn test_tools() -> [ToolSpec; 1] {
        [ToolSpec {
            kind: "function",
            function: FunctionSpec {
                name: "test_tool".into(),
                description: "Test tool".into(),
                parameters: json!({"type":"object"}),
            },
        }]
    }

    #[tokio::test]
    async fn reasoning_effort_retry_and_session_cache_are_model_specific() {
        for (initial, message, expected) in [
            (Some("high"), "unsupported", None),
            (Some("high"), "set reasoning_effort to 'none'", Some("none")),
            (None, "unsupported", Some("none")),
        ] {
            let error = json!({"error":{"param":"reasoning_effort","message":message}});
            let success = json!({"choices":[{"message":{"content":"ok"}}]});
            let (url, requests) = endpoints(vec![
                ("400 Bad Request", error),
                ("200 OK", success.clone()),
                ("200 OK", success.clone()),
                ("200 OK", success.clone()),
                ("200 OK", success.clone()),
                ("200 OK", success),
            ])
            .await;
            let mut client = LlmClient::new(&Config {
                model: "test-model-a".into(),
                reasoning_effort: initial.map(str::to_string),
                ..Config::default()
            });
            client.set_base_url(url);
            let messages = [Message::user("test")];
            let tools = test_tools();
            let cancel = CancellationToken::new();
            for (model, specs) in [
                ("test-model-a", tools.as_slice()),
                ("test-model-a", tools.as_slice()),
                ("test-model-a", &[][..]),
                ("test-model-b", tools.as_slice()),
                ("test-model-a", tools.as_slice()),
            ] {
                client.set_model(model.into());
                let mut text = String::new();
                let output = client
                    .complete(&messages, specs, &mut |delta| text.push_str(delta), &cancel)
                    .await
                    .unwrap();
                assert_eq!(text, "ok");
                assert_eq!(output.content, text);
            }
            let requests = requests.await.unwrap();
            let first = &requests[0].1;
            assert_eq!(first["reasoning_effort"].as_str(), initial);
            let mut retry = first.clone();
            if let Some(effort) = expected {
                retry["reasoning_effort"] = json!(effort);
            } else {
                retry.as_object_mut().unwrap().remove("reasoning_effort");
            }
            for index in [1, 2, 5] {
                assert_eq!(requests[index].1, retry);
            }
            assert_eq!(requests[3].1["reasoning_effort"].as_str(), initial);
            assert!(requests[3].1.get("tools").is_none());
            assert_eq!(requests[4].1["reasoning_effort"].as_str(), initial);
            assert_eq!(requests[4].1["model"], "test-model-b");
        }
    }

    #[tokio::test]
    async fn reasoning_effort_retry_is_bounded_and_requires_tools() {
        let tools = test_tools();
        for specs in [tools.as_slice(), &[][..]] {
            let error = json!({"error":{"param":"reasoning_effort","message":"unsupported"}});
            let replies = vec![("400 Bad Request", error); if specs.is_empty() { 1 } else { 2 }];
            let (url, requests) = endpoints(replies).await;
            let mut client = LlmClient::new(&Config {
                reasoning_effort: Some("high".into()),
                ..Config::default()
            });
            client.set_base_url(url);
            let error = client
                .complete(
                    &[Message::user("test")],
                    specs,
                    &mut |_| {},
                    &CancellationToken::new(),
                )
                .await
                .unwrap_err();
            assert_eq!(
                error.downcast_ref::<UpstreamHttpError>().unwrap().status,
                400
            );
            let requests = requests.await.unwrap();
            assert_eq!(requests[0].1["reasoning_effort"], "high");
            if !specs.is_empty() {
                assert!(requests[1].1.get("reasoning_effort").is_none());
            }
        }
    }

    #[test]
    fn reasoning_effort_retry_requires_a_matching_http_400() {
        for (status, detail, expected) in [
            (
                400,
                r#"{"error":{"param":"reasoning_effort","message":"unsupported"}}"#,
                Some(EffortFallback::Omit),
            ),
            (
                400,
                r#"{"error":{"message":"Reasoning_effort is not supported"}}"#,
                Some(EffortFallback::Omit),
            ),
            (
                400,
                r#"{"error":{"message":"set reasoning_effort to 'none'"}}"#,
                Some(EffortFallback::Use("none".into())),
            ),
            (
                400,
                r#"{"error":{"message":"reasoning_effort was rejected"#,
                Some(EffortFallback::Omit),
            ),
            (
                400,
                r#"{"error":{"param":"tools","message":"invalid tools"}}"#,
                None,
            ),
            (502, "reasoning_effort", None),
        ] {
            let error = anyhow::Error::new(UpstreamHttpError {
                label: "test",
                status,
                detail: detail.into(),
            });
            assert_eq!(reasoning_effort_fallback(&error, Some("high")), expected);
        }
        assert_eq!(
            reasoning_effort_fallback(&anyhow!("reasoning_effort"), Some("high")),
            None
        );
    }

    const NONE_UNSUPPORTED: &str = "Unsupported value: 'reasoning_effort' does not support 'none' with this model. Supported values are: 'low', 'medium', 'high', and 'xhigh'.";

    fn none_unsupported_body() -> Value {
        json!({"error":{
            "message": NONE_UNSUPPORTED,
            "type": "invalid_request_error",
            "param": "reasoning_effort",
            "code": "unsupported_value",
        }})
    }

    fn effort_of(request: &(String, Value)) -> Option<&str> {
        request.1["reasoning_effort"].as_str()
    }

    fn cached_fallbacks(client: &LlmClient) -> usize {
        client.tool_effort_fallbacks.lock().unwrap().len()
    }

    #[tokio::test]
    async fn successful_completion_uses_no_effort_fallback() {
        let success = json!({"choices":[{"message":{"content":"ok"}}]});
        let (url, requests) = endpoints(vec![("200 OK", success)]).await;
        let mut client = LlmClient::new(&Config {
            reasoning_effort: Some("high".into()),
            ..Config::default()
        });
        client.set_base_url(url);
        let mut text = String::new();
        let output = client
            .complete(
                &[Message::user("test")],
                &test_tools(),
                &mut |delta| text.push_str(delta),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(output.content, "ok");
        assert_eq!(text, "ok");
        let requests = requests.await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(effort_of(&requests[0]), Some("high"));
        assert_eq!(cached_fallbacks(&client), 0);
    }

    #[tokio::test]
    async fn unsupported_none_retries_once_with_a_supported_value() {
        for initial in [Some("none"), None] {
            let success = json!({"choices":[{"message":{"content":"ok"}}]});
            let (url, requests) = endpoints(vec![
                ("400 Bad Request", none_unsupported_body()),
                ("200 OK", success.clone()),
                ("200 OK", success),
            ])
            .await;
            let mut client = LlmClient::new(&Config {
                reasoning_effort: initial.map(str::to_string),
                ..Config::default()
            });
            client.set_base_url(url);
            let tools = test_tools();
            for _ in 0..2 {
                let output = client
                    .complete(
                        &[Message::user("test")],
                        &tools,
                        &mut |_| {},
                        &CancellationToken::new(),
                    )
                    .await
                    .unwrap();
                assert_eq!(output.content, "ok");
            }
            let requests = requests.await.unwrap();
            // One rejected request, one retry, then the remembered value.
            assert_eq!(requests.len(), 3);
            assert_eq!(effort_of(&requests[0]), initial);
            assert_eq!(effort_of(&requests[1]), Some("low"));
            assert_eq!(effort_of(&requests[2]), Some("low"));
            assert_eq!(cached_fallbacks(&client), 1);
        }
    }

    #[tokio::test]
    async fn failed_retry_is_not_remembered() {
        let success = json!({"choices":[{"message":{"content":"ok"}}]});
        let (url, requests) = endpoints(vec![
            ("400 Bad Request", none_unsupported_body()),
            (
                "400 Bad Request",
                json!({"error":{"message":"still failing"}}),
            ),
            ("200 OK", success),
        ])
        .await;
        let mut client = LlmClient::new(&Config {
            reasoning_effort: Some("none".into()),
            ..Config::default()
        });
        client.set_base_url(url);
        let tools = test_tools();
        let error = client
            .complete(
                &[Message::user("test")],
                &tools,
                &mut |_| {},
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<UpstreamHttpError>().unwrap().status,
            400
        );
        assert_eq!(cached_fallbacks(&client), 0);
        client
            .complete(
                &[Message::user("test")],
                &tools,
                &mut |_| {},
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let requests = requests.await.unwrap();
        assert_eq!(effort_of(&requests[0]), Some("none"));
        assert_eq!(effort_of(&requests[1]), Some("low"));
        // The next request goes out with the original hint again.
        assert_eq!(effort_of(&requests[2]), Some("none"));
        assert_eq!(cached_fallbacks(&client), 0);
    }

    #[test]
    fn reasoning_effort_fallback_reads_the_supported_values() {
        let use_ = |value: &str| Some(EffortFallback::Use(value.into()));
        for (effort, message, expected) in [
            // "none" is refused, an unset hint may be "none".
            (Some("none"), NONE_UNSUPPORTED, use_("low")),
            (None, NONE_UNSUPPORTED, use_("low")),
            (Some("high"), NONE_UNSUPPORTED, None),
            // The closest accepted value wins; ties go to the weaker one.
            (
                Some("high"),
                "reasoning_effort: supported values are 'minimal' and 'medium'",
                use_("medium"),
            ),
            (
                Some("max"),
                "reasoning_effort: supported values are: 'low', 'medium', 'high', 'xhigh'",
                use_("xhigh"),
            ),
            (
                Some("minimal"),
                "reasoning_effort: supported values are: 'low', 'high'",
                use_("low"),
            ),
            // Without a list, a refusal of "none" is not a request for "none".
            (
                Some("none"),
                "reasoning_effort does not support 'none'",
                use_("low"),
            ),
            (
                None,
                "reasoning_effort does not support 'none'",
                use_("low"),
            ),
            (
                Some("high"),
                "reasoning_effort does not support 'none'",
                Some(EffortFallback::Omit),
            ),
            // A request for "none" still means "none"; sending it again cannot help.
            (
                None,
                "reasoning_effort must be 'none' with tools",
                use_("none"),
            ),
            (
                Some("none"),
                "reasoning_effort must be 'none' with tools",
                None,
            ),
        ] {
            let error = anyhow::Error::new(UpstreamHttpError {
                label: "test",
                status: 400,
                detail: json!({"error":{"param":"reasoning_effort","message":message}}).to_string(),
            });
            assert_eq!(
                reasoning_effort_fallback(&error, effort),
                expected,
                "{effort:?}: {message}"
            );
        }
    }

    #[tokio::test]
    async fn completion_preserves_defaults_tools_and_delivers_final_delta_once() {
        let calls = json!([{"id":"one","type":"function","function":{
            "name":"mistl","arguments":"{\"args\":[\"status\"]}"
        }}]);
        let (url, request) = endpoint(json!({"choices":[{"message":{
            "content":"checking", "tool_calls": calls
        }}]}))
        .await;
        let mut client = LlmClient::new(&Config::default());
        client.set_base_url(url);
        let mut text = String::new();
        let output = client
            .complete(
                &[Message::user("status")],
                &crate::agent::mistl_tool::tool_specs(),
                &mut |delta| text.push_str(delta),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(text, "checking");
        assert_eq!(output.content, text);
        assert_eq!(serde_json::to_value(output.tool_calls).unwrap(), calls);
        let (path, body) = request.await.unwrap();
        assert!(path.starts_with("POST /v1/chat/completions "));
        assert_eq!(body["model"], "");
        assert!(body.get("reasoning_effort").is_none());
        assert_eq!(body["tools"].as_array().unwrap().len(), 2);
        assert_eq!(
            body["messages"],
            json!([{"role":"user","content":"status"}])
        );
    }

    #[tokio::test]
    async fn model_catalog_is_sorted_and_deduplicated() {
        let (url, request) = endpoint(json!({"data":[{"id":"z"},{"id":"a"},{"id":"z"}]})).await;
        let mut client = LlmClient::new(&Config::default());
        client.set_base_url(url);
        assert_eq!(
            client.list_models(&CancellationToken::new()).await.unwrap(),
            ["a", "z"]
        );
        assert!(request.await.unwrap().0.starts_with("GET /v1/models "));
    }

    #[tokio::test]
    async fn cancelled_completion_does_not_issue_a_request() {
        let mut client = LlmClient::new(&Config::default());
        client.set_base_url("http://127.0.0.1:1/v1".into());
        let cancel = CancellationToken::new();
        cancel.cancel();
        let error = client
            .complete(&[], &[], &mut |_| {}, &cancel)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "cancelled");
    }

    #[test]
    fn converts_native_history_without_losing_tool_fields() {
        let calls = vec![ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "mistl".into(),
                arguments: r#"{"args":["status"]}"#.into(),
            },
        }];
        let message = Message {
            role: Role::Assistant,
            content: None,
            tool_calls: calls.clone(),
            tool_call_id: None,
        };
        let converted = chat_message(&message).unwrap();
        assert_eq!(converted.role, "assistant");
        assert_eq!(converted.content, "");
        assert_eq!(
            converted.tool_calls,
            Some(serde_json::to_value(calls).unwrap())
        );
        let result = chat_message(&Message::tool_result("call_1", "ok")).unwrap();
        assert_eq!(result.role, "tool");
        assert_eq!(result.tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(result.content, "ok");
        assert!(
            chat_message(&Message::user("hi"))
                .unwrap()
                .tool_calls
                .is_none()
        );
    }

    #[test]
    fn unsupported_tools_requires_typed_http_400() {
        for (status, detail, expected) in [
            (400, "tools_unsupported", true),
            (400, "other", false),
            (502, "tools_unsupported", false),
        ] {
            let error = anyhow::Error::new(UpstreamHttpError {
                label: "test",
                status,
                detail: detail.into(),
            })
            .context("request failed");
            assert_eq!(is_tools_unsupported(&error), expected);
        }
        assert!(!is_tools_unsupported(&anyhow!("tools_unsupported")));
    }
}
