use crate::{
    Endpoint, RunArgs,
    cache::Cache,
    clean,
    engine::Process,
    session::{self, Owner, POLL, Signal, Signals},
};
use anyhow::{Context, Result, bail, ensure};
use reqwest::Client;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, IsTerminal, Read, Write},
    thread,
};
use tokio::sync::mpsc;

pub(crate) enum Watch<'a> {
    Owned {
        owner: &'a Owner,
        process: &'a mut Process,
    },
    Reused {
        cache: &'a Cache,
        id: &'a str,
    },
}

impl Watch<'_> {
    pub async fn finished(&mut self) -> Result<()> {
        loop {
            match self {
                Self::Owned { owner, process } => {
                    if owner.stopping() {
                        return Ok(());
                    }
                    process.check()?;
                }
                Self::Reused { cache, id } => {
                    if !session::running(cache, id)? {
                        bail!("The serve session ended. Run `mistl lm run` again to continue.");
                    }
                }
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

#[derive(Serialize)]
struct Message {
    role: &'static str,
    content: String,
}

pub(crate) async fn run(
    args: RunArgs,
    client: &Client,
    endpoint: &Endpoint,
    mut watch: Watch<'_>,
    signals: &mut Signals,
) -> Result<()> {
    let mut messages = Vec::new();
    if let Some(text) = args.system {
        messages.push(Message {
            role: "system",
            content: text,
        });
    }
    let system = messages.len();
    let is_tty = io::stdin().is_terminal();
    let has_args = !args.prompt.is_empty();
    if !is_tty || has_args {
        let mut prompt = args.prompt.join(" ");
        if !is_tty {
            let receiver = pipe_input()?;
            let input = tokio::select! {
                input = receiver => input.context("Reading piped stdin")??,
                _ = signals.next() => bail!("Interrupted."),
                end = watch.finished() => return end.and(Err(stopped())),
            };
            if !input.is_empty() {
                if has_args {
                    prompt.push_str("\n\n");
                }
                prompt.push_str(&input);
            }
        }
        messages.push(Message {
            role: "user",
            content: prompt,
        });
        ensure!(
            !messages[system].content.trim().is_empty(),
            "The prompt is empty. Pass it as an argument or on stdin."
        );
        return tokio::select! {
            answer = complete(client, endpoint, &messages, args.think, args.verbose) => answer.map(|_| ()),
            _ = signals.next() => Err(anyhow::anyhow!("Interrupted.")),
            end = watch.finished() => end.and(Err(stopped())),
        };
    }

    let mut lines = terminal_input()?;
    loop {
        {
            let mut stderr = io::stderr().lock();
            write!(stderr, ">>> ")?;
            stderr.flush()?;
        }
        let line = tokio::select! {
            line = lines.recv() => line.transpose().context("Reading stdin")?,
            _ = signals.next() => return Ok(()),
            end = watch.finished() => return end,
        };
        let Some(line) = line else { return Ok(()) };
        let prompt = line.trim_end_matches(['\r', '\n']);
        match prompt.trim() {
            "" => continue,
            "/bye" | "/exit" => return Ok(()),
            "/clear" => {
                messages.truncate(system);
                eprintln!("Conversation cleared.");
                continue;
            }
            "/help" => {
                eprintln!(
                    "/clear clears the conversation. /bye and /exit end the session. Ctrl-C interrupts an answer or exits at the prompt."
                );
                continue;
            }
            _ => {}
        }

        messages.push(Message {
            role: "user",
            content: prompt.into(),
        });
        let result = tokio::select! {
            answer = complete(client, endpoint, &messages, args.think, args.verbose) => Some(answer),
            signal = signals.next() => match signal {
                Signal::Terminate => return Ok(()),
                Signal::Interrupt => None,
            },
            end = watch.finished() => return end,
        };
        match result {
            Some(Ok(content)) => messages.push(Message {
                role: "assistant",
                content,
            }),
            Some(Err(error)) if crate::broken_pipe(&error) => return Ok(()),
            Some(Err(error)) if error.is::<ContextLimit>() => {
                messages.pop();
                eprintln!("{error}");
            }
            Some(Err(error)) => {
                messages.pop();
                return Err(error);
            }
            None => {
                messages.pop();
                eprintln!("\nAnswer interrupted.");
            }
        }
    }
}

fn stopped() -> anyhow::Error {
    anyhow::anyhow!("The session was stopped before the answer finished.")
}

fn pipe_input() -> Result<tokio::sync::oneshot::Receiver<io::Result<String>>> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    thread::Builder::new()
        .name("mistlm-stdin".into())
        .spawn(move || {
            let mut input = String::new();
            let result = io::stdin().lock().read_to_string(&mut input).map(|_| input);
            let _ = sender.send(result);
        })
        .context("Starting the stdin reader")?;
    Ok(receiver)
}

fn terminal_input() -> Result<mpsc::Receiver<io::Result<String>>> {
    let (sender, receiver) = mpsc::channel(1);
    thread::Builder::new()
        .name("mistlm-stdin".into())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            loop {
                let mut line = String::new();
                match stdin.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if sender.blocking_send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        let _ = sender.blocking_send(Err(error));
                        break;
                    }
                }
            }
        })
        .context("Starting the terminal reader")?;
    Ok(receiver)
}

#[derive(Debug)]
struct ContextLimit(String);

impl std::fmt::Display for ContextLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}. Use /clear in the REPL, send a shorter prompt, or raise --ctx.",
            self.0
        )
    }
}
impl std::error::Error for ContextLimit {}

fn server_error(value: &Value, fallback: &str) -> anyhow::Error {
    let message = clean(
        value["message"]
            .as_str()
            .or_else(|| value.as_str())
            .unwrap_or(fallback),
    );
    let code = value["type"].as_str().unwrap_or_default();
    let lower = message.to_ascii_lowercase();
    if code.contains("context")
        || lower.contains("context")
            && ["exceed", "limit", "small", "long", "overflow"]
                .iter()
                .any(|term| lower.contains(term))
    {
        return ContextLimit(message).into();
    }
    anyhow::anyhow!(
        "The engine rejected the chat request ({message}). Check `mistl lm ps` and the engine log."
    )
}

async fn complete(
    client: &Client,
    endpoint: &Endpoint,
    messages: &[Message],
    think: bool,
    verbose: bool,
) -> Result<String> {
    let sent = std::time::Instant::now();
    let mut first = None;
    let mut request = json!({
            "model": endpoint.model, "messages": messages, "stream": true,
            "chat_template_kwargs": {"enable_thinking": think},
            "temperature": if think { 0.6 } else { 0.7 },
            "top_p": if think { 0.95 } else { 0.8 },
            "top_k": 20
    });
    if verbose {
        // MLX-LM reports the timings only together with the token counts.
        request["stream_options"] = json!({"include_usage": true});
    }
    let mut response = client
        .post(format!("{}/chat/completions", endpoint.base_url))
        .bearer_auth(&endpoint.api_key)
        .json(&request)
        .send()
        .await
        .context("Connecting to the engine. Check `mistl lm ps` and the engine log")?;
    if !response.status().is_success() {
        let status = response.status();
        let value = response.json::<Value>().await.unwrap_or(Value::Null);
        let error = value.get("error").unwrap_or(&value);
        return Err(server_error(error, &format!("HTTP {status}")));
    }
    let mut sse = Sse::default();
    let mut answer = String::new();
    let mut timings = None;
    let mut reasoning = false;
    let stderr_tty = io::stderr().is_terminal();
    let mut event = |data: &[u8]| -> Result<()> {
        if data == b"[DONE]" {
            return Ok(());
        }
        let value: Value = serde_json::from_slice(data)
            .context("Invalid chat event from the engine. Check the engine log and retry")?;
        if let Some(error) = value.get("error") {
            return Err(server_error(error, "chat stream error"));
        }
        let delta = &value["choices"][0]["delta"];
        if ["content", "reasoning_content"]
            .iter()
            .any(|key| delta[key].as_str().is_some_and(|text| !text.is_empty()))
        {
            first.get_or_insert_with(|| sent.elapsed());
        }
        if think
            && let Some(text) = delta["reasoning_content"]
                .as_str()
                .filter(|text| !text.is_empty())
        {
            let mut stderr = io::stderr().lock();
            let text = clean(text);
            if stderr_tty {
                write!(stderr, "\x1b[2m{text}\x1b[0m")?;
            } else {
                write!(stderr, "{text}")?;
            }
            stderr.flush()?;
            reasoning = true;
        }
        if let Some(text) = delta["content"].as_str().filter(|text| !text.is_empty()) {
            if reasoning {
                writeln!(io::stderr())?;
                reasoning = false;
            }
            let text = clean(text);
            let mut stdout = io::stdout().lock();
            write!(stdout, "{text}")?;
            stdout.flush()?;
            answer.push_str(&text);
        }
        if verbose && let Some(value) = value.get("timings") {
            timings = Some(value.clone());
        }
        Ok(())
    };
    while let Some(chunk) = response
        .chunk()
        .await
        .context("Reading chat from the engine. Check the engine log and retry")?
    {
        sse.push(&chunk, &mut event)?;
        if sse.done {
            break;
        }
    }
    sse.finish(&mut event)?;
    ensure!(
        sse.done,
        "The chat stream ended before [DONE]. Check the engine log and retry."
    );
    if reasoning {
        writeln!(io::stderr())?;
    }
    if !answer.ends_with('\n') {
        let mut stdout = io::stdout().lock();
        writeln!(stdout)?;
        stdout.flush()?;
    }
    if verbose && let Some(first) = first {
        eprintln!("First token  {} ms after the request", first.as_millis());
    }
    if let Some(timings) = timings {
        for (label, count, ms, rate) in [
            ("Prompt", "prompt_n", "prompt_ms", "prompt_per_second"),
            (
                "Prediction",
                "predicted_n",
                "predicted_ms",
                "predicted_per_second",
            ),
        ] {
            if let (Some(count), Some(ms), Some(rate)) = (
                timings[count].as_u64(),
                timings[ms].as_f64(),
                timings[rate].as_f64(),
            ) {
                eprintln!("{label}  {count} tokens, {ms:.0} ms, {rate:.2} tokens/s");
            }
        }
    }
    Ok(answer)
}

#[derive(Default)]
pub(crate) struct Sse {
    line: Vec<u8>,
    data: Vec<u8>,
    pub(crate) done: bool,
    after_cr: bool,
}

impl Sse {
    pub(crate) fn push(
        &mut self,
        mut bytes: &[u8],
        event: &mut impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        while !bytes.is_empty() && !self.done {
            if self.after_cr {
                self.after_cr = false;
                bytes = bytes.strip_prefix(b"\n").unwrap_or(bytes);
            }
            let end = bytes.iter().position(|b| matches!(b, b'\n' | b'\r'));
            let size = end.unwrap_or(bytes.len());
            ensure!(
                self.line.len() + self.data.len() + size <= 1_048_576,
                "Chat event is too large. Check the engine log."
            );
            self.line.extend_from_slice(&bytes[..size]);
            let Some(end) = end else { break };
            self.after_cr = bytes[end] == b'\r';
            bytes = &bytes[end + 1..];
            self.line(event)?;
        }
        Ok(())
    }

    fn line(&mut self, event: &mut impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        if self.line.is_empty() {
            self.dispatch(event)?;
        } else if let Some(data) = self.line.strip_prefix(b"data:") {
            if !self.data.is_empty() {
                self.data.push(b'\n');
            }
            self.data
                .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
        }
        self.line.clear();
        Ok(())
    }

    fn dispatch(&mut self, event: &mut impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        if !self.data.is_empty() {
            self.done = self.data == b"[DONE]";
            event(&self.data)?;
            self.data.clear();
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self, event: &mut impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        if !self.line.is_empty() {
            self.line(event)?;
        }
        self.dispatch(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_byte_split_utf8_crlf_and_multiple_data_lines() {
        let stream = ": comment\r\ndata: {\"delta\":\r\ndata: \"東京🦀\"}\r\n\r\ndata:[DONE]\r\r";
        let mut sse = Sse::default();
        let mut events = Vec::new();
        let mut event = |data: &[u8]| {
            events.push(String::from_utf8(data.to_vec()).unwrap());
            Ok(())
        };
        for byte in stream.bytes() {
            sse.push(&[byte], &mut event).unwrap();
        }
        sse.finish(&mut event).unwrap();
        assert!(sse.done);
        assert_eq!(
            serde_json::from_str::<Value>(&events[0]).unwrap()["delta"],
            "東京🦀"
        );
        assert_eq!(events[1], "[DONE]");
    }

    #[test]
    fn incomplete_stream_has_no_done_marker() {
        let mut sse = Sse::default();
        sse.push(b"data: {\"choices\":[]}\n\n", &mut |_| Ok(()))
            .unwrap();
        sse.finish(&mut |_| Ok(())).unwrap();
        assert!(!sse.done);
    }

    #[test]
    fn strips_control_characters_and_explains_context_errors() {
        assert_eq!(clean("a\x1b[31m\x07b\x7f\u{009b}\r\n\tc"), "a[31mb\n\tc");
        let error = server_error(
            &json!({"message": "request exceeds the available context size"}),
            "",
        );
        assert!(error.is::<ContextLimit>());
        assert!(error.to_string().contains("/clear"));
    }
}
