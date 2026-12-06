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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EffortFallback {
    Omit,
    Disable,
}

impl EffortFallback {
    fn apply(self, upstream: &mut UpstreamConfig) {
        upstream.reasoning_effort = match self {
            Self::Omit => None,
            Self::Disable => Some("none".into()),
        };
    }
}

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
    // An omitted hint can inherit mistl's daemon default. An explicit "none"
    // also handles providers that require it when using function tools.
    let suggests_none = message.contains("'none'")
        || message.contains("\"none\"")
        || message.contains("to none")
        || message.contains("=none");
    let fallback = if effort.is_none() || suggests_none {
        EffortFallback::Disable
    } else {
        EffortFallback::Omit
    };
    match (fallback, effort) {
        (EffortFallback::Disable, Some("none")) => None,
        _ => Some(fallback),
    }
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
                .copied()
        } else {
            None
        };
        if let Some(fallback) = fallback {
            fallback.apply(&mut upstream);
        }
        let result = Self::request(&upstream, &messages, &options, on_delta, cancel).await;
        let output = if options.tools.is_some()
            && fallback.is_none()
            && let Err(error) = &result
            && let Some(fallback) =
                reasoning_effort_fallback(error, upstream.reasoning_effort.as_deref())
        {
            self.tool_effort_fallbacks
                .lock()
                .expect("agent tool effort lock")
                .insert(upstream.model.clone(), fallback);
            fallback.apply(&mut upstream);
            Self::request(&upstream, &messages, &options, on_delta, cancel).await?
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
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let error = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(format!("http://{address}/v1/chat/completions"))
            .send()
            .await
            .unwrap_err();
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
                Some(EffortFallback::Disable),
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
