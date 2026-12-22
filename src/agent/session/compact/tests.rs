use std::collections::HashSet;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use super::*;
use crate::agent::session::tests::test_agent;
use crate::agent::session::{Endpoint, TurnError};
use crate::agent::types::{ApprovalMode, ToolMode};

/// Serve every completion request with `reply(index, request)` and record it.
async fn serve(
    agent: &mut Agent,
    mut reply: impl FnMut(usize, &Value) -> (u16, Value) + Send + 'static,
) -> mpsc::UnboundedReceiver<Value> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    agent
        .llm
        .set_base_url(format!("http://{}/v1", listener.local_addr().unwrap()));
    agent.endpoint = Endpoint::Ready;
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        for index in 0.. {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let mut socket = BufReader::new(socket);
            let mut length = 0;
            let mut line = String::new();
            while line != "\r\n" {
                line.clear();
                socket.read_line(&mut line).await.unwrap();
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            socket.read_exact(&mut body).await.unwrap();
            let request: Value = serde_json::from_slice(&body).unwrap();
            let (status, body) = reply(index, &request);
            let _ = tx.send(request);
            let body = body.to_string();
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        }
    });
    rx
}

fn answer(text: &str) -> (u16, Value) {
    let message = json!({"role":"assistant","content":text});
    (200, json!({"choices":[{"message":message}]}))
}

fn tool_call(mode: ToolMode, index: usize) -> (u16, Value) {
    if mode == ToolMode::Prompt {
        return answer(&format!(
            "```tool\n{{\"name\":\"missing_{index}\",\"arguments\":{{}}}}\n```"
        ));
    }
    let call = json!({"id":format!("c{index}"),"type":"function",
        "function":{"name":format!("missing_{index}"),"arguments":"{}"}});
    let message = json!({"role":"assistant","content":null,"tool_calls":[call]});
    (200, json!({"choices":[{"message":message}]}))
}

fn error(status: u16, message: &str) -> (u16, Value) {
    (status, json!({"error":{"message":message}}))
}

fn is_summary(request: &Value) -> bool {
    request["messages"][0]["content"] == SUMMARY_SYSTEM
}

fn drain(requests: &mut mpsc::UnboundedReceiver<Value>) -> Vec<Value> {
    std::iter::from_fn(|| requests.try_recv().ok()).collect()
}

/// Every tool result follows its call, and every call has its result.
fn assert_valid(request: &Value) {
    let messages = request["messages"].as_array().unwrap();
    assert!(messages.len() <= 256, "{} messages", messages.len());
    assert_eq!(messages[0]["role"], "system");
    let mut open = HashSet::new();
    for message in messages {
        if message["role"] == "tool" {
            assert!(open.remove(message["tool_call_id"].as_str().unwrap()));
            continue;
        }
        assert!(open.is_empty(), "unanswered calls: {open:?}");
        for call in message["tool_calls"].as_array().into_iter().flatten() {
            open.insert(call["id"].as_str().unwrap());
        }
    }
    assert!(open.is_empty());
}

fn long_history(agent: &mut Agent, turns: usize) {
    agent.messages.push(Message::system("system"));
    for i in 0..turns {
        agent
            .messages
            .push(Message::user(format!("question {i} {}", "x".repeat(1000))));
        agent
            .messages
            .push(Message::assistant(format!("answer {i}")));
    }
}

#[tokio::test]
async fn one_turn_runs_past_every_message_limit() {
    for mode in [ToolMode::Native, ToolMode::Prompt] {
        let (mut agent, _events) = test_agent(ApprovalMode::Ask);
        agent.mode = mode;
        let mut calls = 0;
        let mut requests = serve(&mut agent, move |_, request| {
            if is_summary(request) {
                return answer("SUMMARY");
            }
            calls += 1;
            if calls <= 300 {
                tool_call(mode, calls)
            } else {
                answer("done")
            }
        })
        .await;
        agent.messages.push(Message::system("system"));
        let result = agent
            .run_turn("the original task".into(), &CancellationToken::new())
            .await;
        assert_eq!(result.unwrap(), "done");
        let requests = drain(&mut requests);
        let (summaries, normal): (Vec<_>, Vec<_>) = requests.iter().partition(|r| is_summary(r));
        assert_eq!(normal.len(), 301);
        assert!(!summaries.is_empty());
        normal.iter().for_each(|request| assert_valid(request));
        let last = normal.last().unwrap()["messages"].to_string();
        assert!(last.contains("SUMMARY") && last.contains("the original task"));
    }
}

#[tokio::test]
async fn an_explicit_step_limit_still_applies() {
    let (mut agent, _events) = test_agent(ApprovalMode::Ask);
    agent.cfg.max_steps = Some(2);
    let mut requests = serve(&mut agent, |i, _| tool_call(ToolMode::Native, i)).await;
    agent.messages.push(Message::system("system"));
    let result = agent
        .run_turn("task".into(), &CancellationToken::new())
        .await;
    assert!(matches!(result, Err(TurnError::RoundLimit(2))));
    assert_eq!(drain(&mut requests).len(), 2);
}

#[tokio::test]
async fn a_full_window_is_compacted_before_the_call() {
    let (mut agent, _events) = test_agent(ApprovalMode::Ask);
    agent.context = Context::new(12_000);
    long_history(&mut agent, 60);
    let mut requests = serve(&mut agent, |_, request| {
        answer(if is_summary(request) { "SUMMARY" } else { "ok" })
    })
    .await;
    let token = CancellationToken::new();
    agent.run_turn("newest".into(), &token).await.unwrap();
    let requests = drain(&mut requests);
    assert_eq!(requests.len(), 2);
    assert!(is_summary(&requests[0]) && requests[0].get("tools").is_none());
    assert_valid(&requests[1]);
    let messages = requests[1]["messages"].as_array().unwrap();
    assert!(messages.len() < 40);
    assert_eq!(messages.last().unwrap()["content"], "newest");
    assert!(messages[1].to_string().contains("SUMMARY"));
}

#[tokio::test]
async fn a_refused_request_is_compacted_and_the_smaller_window_remembered() {
    let (mut agent, _events) = test_agent(ApprovalMode::Ask);
    long_history(&mut agent, 40);
    let mut requests = serve(&mut agent, |index, request| {
        if index == 0 {
            error(400, "This model's maximum context length is 8192 tokens")
        } else if is_summary(request) {
            answer("SUMMARY")
        } else {
            answer("ok")
        }
    })
    .await;
    let token = CancellationToken::new();
    agent.run_turn("newest".into(), &token).await.unwrap();
    assert_eq!(drain(&mut requests).len(), 3);
    assert!(agent.context.window < agent.context.configured);
    agent.context.reset();
    assert_eq!(agent.context.window, agent.context.configured);
}

#[tokio::test]
async fn an_overflow_is_survived_without_a_summary_but_other_failures_keep_history() {
    let token = CancellationToken::new();
    let (mut agent, _events) = test_agent(ApprovalMode::Ask);
    long_history(&mut agent, 40);
    let mut requests = serve(&mut agent, |index, request| match index {
        0 => error(400, "prompt is too long"),
        _ if is_summary(request) => error(401, "no"),
        _ => answer("ok"),
    })
    .await;
    agent.run_turn("newest".into(), &token).await.unwrap();
    let last = drain(&mut requests).pop().unwrap();
    assert!(last["messages"][1].to_string().contains("question 0"));

    // The provider is down: nothing may be thrown away.
    let (mut agent, _events) = test_agent(ApprovalMode::Ask);
    long_history(&mut agent, 40);
    let before = agent.messages.clone();
    let mut requests = serve(&mut agent, |_, _| error(502, "upstream backend error")).await;
    assert!(agent.run_turn("newest".into(), &token).await.is_err());
    assert_eq!(agent.messages[..before.len()], before);
    // The first attempt, three retries and one summary attempt.
    assert_eq!(drain(&mut requests).len(), 5);
}

#[tokio::test]
async fn passing_failures_are_retried_and_permanent_ones_are_not() {
    let token = CancellationToken::new();
    let (mut agent, _events) = test_agent(ApprovalMode::Ask);
    agent.messages.push(Message::system("system"));
    let mut requests = serve(&mut agent, |index, _| match index {
        0 => error(429, "too many tokens per minute"),
        1 => error(503, "busy"),
        _ => answer("ok"),
    })
    .await;
    assert_eq!(agent.run_turn("a".into(), &token).await.unwrap(), "ok");
    assert_eq!(drain(&mut requests).len(), 3);

    let mut requests = serve(&mut agent, |_, _| error(401, "bad key")).await;
    assert!(agent.run_turn("b".into(), &token).await.is_err());
    assert_eq!(drain(&mut requests).len(), 1);
}

#[tokio::test]
async fn compact_command_summarizes_everything_but_the_last_exchange() {
    let (mut agent, mut events) = test_agent(ApprovalMode::Ask);
    let token = CancellationToken::new();
    agent.compact_now("", &token).await;
    assert!(
        matches!(events.try_recv().unwrap(), AgentEvent::Info(m) if m == "nothing was compacted")
    );
    long_history(&mut agent, 3);
    let mut requests = serve(&mut agent, |_, _| answer("SUMMARY")).await;
    agent.compact_now("the paths", &token).await;
    let request = drain(&mut requests).pop().unwrap();
    assert!(
        request["messages"][1]
            .to_string()
            .contains("focus on: the paths")
    );
    assert_eq!(agent.messages.len(), 3);
    assert_eq!(agent.messages[2], Message::assistant("answer 2"));
}

#[test]
fn huge_recent_results_are_shortened_in_both_modes() {
    for result in [
        Message::tool_result("c", "日本語".repeat(20_000)),
        Message::user(format!("{RESULTS_HEADER}\n{}", "x".repeat(100_000))),
    ] {
        let mut messages = vec![Message::system("s"), Message::user("task"), result];
        assert_eq!(recent_start(&messages, 10), 1);
        assert!(shorten_results(&mut messages, 2000));
        assert!(tokens_of(&messages) < 2000);
        assert_eq!(messages[1], Message::user("task"));
        assert!(!shorten_results(&mut messages, 2000));
    }
}
