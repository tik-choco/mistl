use crate::{Endpoint, cache};
use anyhow::{Context, Result};
use reqwest::{
    Client, Method, StatusCode, Url,
    header::{self, HeaderValue},
};
use serde::Serialize;
use serde_json::json;
use std::{
    borrow::Cow,
    fs::File,
    io::{self, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{
        TcpListener, TcpStream,
        tcp::{ReadHalf, WriteHalf},
    },
    sync::{Semaphore, SemaphorePermit},
    task::JoinSet,
};

const MAX_HEADERS: usize = 64 * 1024;
const MAX_BODY: usize = 16 * 1024 * 1024;

type Reader<'a> = BufReader<ReadHalf<'a>>;

pub(crate) struct Proxy {
    listener: TcpListener,
    state: Arc<State>,
}

struct State {
    client: Client,
    upstream: String,
    api_key: String,
    authorization: String,
    slots: Semaphore,
    queue: Semaphore,
    parallel: u32,
    queue_limit: u32,
    queue_wait: Duration,
    log: Mutex<File>,
}

impl Proxy {
    pub(crate) async fn bind(
        mut endpoint: Endpoint,
        client: Client,
        parallel: u32,
        queue_limit: u32,
        queue_wait: Duration,
        log: &Path,
    ) -> Result<(Self, Endpoint)> {
        let upstream = Url::parse(&endpoint.base_url)?
            .origin()
            .ascii_serialization();
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .context("Binding the parallel mistl lm endpoint")?;
        endpoint.base_url = format!("http://{}/v1", listener.local_addr()?);
        let state = Arc::new(State {
            client,
            upstream,
            api_key: endpoint.api_key.clone(),
            authorization: format!("Bearer {}", endpoint.api_key),
            slots: Semaphore::new(parallel as usize),
            queue: Semaphore::new(queue_limit as usize),
            parallel,
            queue_limit,
            queue_wait,
            log: Mutex::new(cache::new_file(log)?),
        });
        Ok((Self { listener, state }, endpoint))
    }

    pub(crate) async fn run(self) -> Result<()> {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                result = self.listener.accept() => {
                    let (socket, _) = result.context("Accepting a parallel mistl lm connection")?;
                    let state = Arc::clone(&self.state);
                    let waiting = state.queue_limit as usize - state.queue.available_permits();
                    let entry = Entry::new(state.parallel, waiting);
                    connections.spawn(async move { state.handle(socket, entry).await });
                }
                Some(result) = connections.join_next(), if !connections.is_empty() => result?,
            }
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Ok,
    QueueFull,
    QueueTimeout,
    ClientGone,
    UpstreamError,
    BadRequest,
    Unauthorized,
}

#[derive(Serialize)]
struct Entry {
    t: u128,
    method: String,
    path: String,
    outcome: Outcome,
    status: Option<u16>,
    queue_ms: u128,
    run_ms: u128,
    slots: u32,
    waiting: usize,
}

impl Entry {
    fn new(slots: u32, waiting: usize) -> Self {
        Self {
            t: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            method: String::new(),
            path: String::new(),
            outcome: Outcome::ClientGone,
            status: None,
            queue_ms: 0,
            run_ms: 0,
            slots,
            waiting,
        }
    }
}

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
enum Rejection {
    BadRequest,
    TooLarge,
    LengthRequired,
    MethodNotAllowed,
    Unauthorized,
    QueueFull,
    QueueTimeout,
    ClientGone,
    EngineUnavailable,
}

impl From<io::Error> for Rejection {
    fn from(_: io::Error) -> Self {
        Self::ClientGone
    }
}

struct Request {
    method: Method,
    target: String,
    authorization: HeaderValue,
    content_type: Option<HeaderValue>,
    body: Vec<u8>,
}

impl State {
    async fn handle(&self, mut socket: TcpStream, mut entry: Entry) {
        let (read, mut write) = socket.split();
        let mut read = BufReader::new(read);
        entry.outcome = match self.proxy_request(&mut read, &mut write, &mut entry).await {
            Ok(outcome) => outcome,
            Err(reason) => self.reject(&mut write, &mut entry, reason).await,
        };
        // The log contains request metadata only. Query strings can carry
        // user data, and a caller may put the key in an unexpected field.
        entry.method = entry.method.replace(&self.api_key, "[redacted]");
        entry.path = entry.path.replace(&self.api_key, "[redacted]");
        let mut line = serde_json::to_vec(&entry).expect("serializing queue log entry");
        line.push(b'\n');
        if let Err(error) = self.log.lock().unwrap().write_all(&line) {
            eprintln!("Writing the mistl lm queue log failed. {error}");
        }
    }

    async fn proxy_request(
        &self,
        read: &mut Reader<'_>,
        write: &mut WriteHalf<'_>,
        entry: &mut Entry,
    ) -> Result<Outcome, Rejection> {
        let request = read_request(read, write, self.authorization.as_bytes(), entry).await?;
        let _slot = if request.method == Method::POST {
            Some(self.admit(read, entry).await?)
        } else {
            None
        };
        let started = Instant::now();
        let outcome = match self.forward(request, write, entry).await {
            Err(reason) => self.reject(write, entry, reason).await,
            Ok(outcome) => outcome,
        };
        entry.run_ms = started.elapsed().as_millis();
        Ok(outcome)
    }

    async fn admit(
        &self,
        read: &mut Reader<'_>,
        entry: &mut Entry,
    ) -> Result<SemaphorePermit<'_>, Rejection> {
        if let Ok(slot) = self.slots.try_acquire() {
            return Ok(slot);
        }
        // The queue permit counts this waiter until acquisition, timeout,
        // disconnect, or task cancellation.
        let _waiting = self.queue.try_acquire().map_err(|_| Rejection::QueueFull)?;
        let started = Instant::now();
        let mut byte = [0];
        let result = tokio::select! {
            biased;
            result = read.read(&mut byte) => match result {
                Ok(0) | Err(_) => Err(Rejection::ClientGone),
                Ok(_) => Err(Rejection::BadRequest),
            },
            _ = tokio::time::sleep(self.queue_wait) => Err(Rejection::QueueTimeout),
            result = self.slots.acquire() => result.map_err(|_| Rejection::EngineUnavailable),
        };
        entry.queue_ms = started.elapsed().as_millis();
        result
    }

    async fn forward(
        &self,
        request: Request,
        write: &mut WriteHalf<'_>,
        entry: &mut Entry,
    ) -> Result<Outcome, Rejection> {
        let mut upstream = self
            .client
            .request(
                request.method,
                format!("{}{}", self.upstream, request.target),
            )
            .header(header::AUTHORIZATION, request.authorization);
        if let Some(content_type) = request.content_type {
            upstream = upstream.header(header::CONTENT_TYPE, content_type);
        }
        if !request.body.is_empty() {
            upstream = upstream.body(request.body);
        }
        let mut upstream = upstream
            .send()
            .await
            .map_err(|_| Rejection::EngineUnavailable)?;
        let status = upstream.status();
        let content_type = upstream.headers().get(header::CONTENT_TYPE);
        let has_body = !status.is_informational()
            && !matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED);
        entry.status = Some(status.as_u16());
        write
            .write_all(&response_head(
                status,
                content_type,
                entry.queue_ms,
                has_body,
            ))
            .await?;
        if !has_body {
            return Ok(Outcome::Ok);
        }
        write.flush().await?;
        loop {
            match upstream.chunk().await {
                Ok(Some(chunk)) if chunk.is_empty() => {}
                Ok(Some(chunk)) => {
                    let size = format!("{:x}\r\n", chunk.len());
                    write.write_all(size.as_bytes()).await?;
                    write.write_all(&chunk).await?;
                    write.write_all(b"\r\n").await?;
                    write.flush().await?;
                }
                Ok(None) => break,
                Err(_) => return Ok(Outcome::UpstreamError),
            }
        }
        write.write_all(b"0\r\n\r\n").await?;
        write.flush().await?;
        Ok(Outcome::Ok)
    }

    async fn reject(
        &self,
        write: &mut WriteHalf<'_>,
        entry: &mut Entry,
        reason: Rejection,
    ) -> Outcome {
        let (status, code, message, outcome): (_, _, Cow<'_, str>, _) = match reason {
            Rejection::ClientGone => return Outcome::ClientGone,
            Rejection::BadRequest => (
                StatusCode::BAD_REQUEST,
                "bad_request",
                "mistl lm: invalid HTTP request".into(),
                Outcome::BadRequest,
            ),
            Rejection::TooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "bad_request",
                "mistl lm: HTTP request is too large".into(),
                Outcome::BadRequest,
            ),
            Rejection::LengthRequired => (
                StatusCode::LENGTH_REQUIRED,
                "bad_request",
                "mistl lm: send request bodies with Content-Length".into(),
                Outcome::BadRequest,
            ),
            Rejection::MethodNotAllowed => (
                StatusCode::METHOD_NOT_ALLOWED,
                "bad_request",
                "mistl lm: use GET or POST".into(),
                Outcome::BadRequest,
            ),
            Rejection::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "mistl lm: a valid bearer key is required".into(),
                Outcome::Unauthorized,
            ),
            Rejection::QueueFull => (
                StatusCode::SERVICE_UNAVAILABLE,
                "queue_full",
                format!(
                    "mistl lm: all {} slots are busy and the queue of {} is full; retry later",
                    self.parallel, self.queue_limit
                )
                .into(),
                Outcome::QueueFull,
            ),
            Rejection::QueueTimeout => {
                let limit = self.queue_wait.as_secs();
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "queue_timeout",
                    format!(
                        "mistl lm: waited {limit} s for a free slot (limit {limit} s); the request was not started"
                    ).into(),
                    Outcome::QueueTimeout,
                )
            }
            Rejection::EngineUnavailable => (
                StatusCode::BAD_GATEWAY,
                "engine_unavailable",
                "mistl lm: could not reach llama-server".into(),
                Outcome::UpstreamError,
            ),
        };
        send_error(write, entry, status, code, &message, outcome).await
    }
}

async fn read_request(
    read: &mut (impl AsyncBufRead + Unpin),
    write: &mut (impl AsyncWrite + Unpin),
    authorization: &[u8],
    entry: &mut Entry,
) -> Result<Request, Rejection> {
    let headers = read_headers(read).await?;
    let mut lines = headers.split(|byte| *byte == b'\n');
    let request_line = lines
        .next()
        .and_then(|line| line.strip_suffix(b"\r"))
        .and_then(|line| std::str::from_utf8(line).ok())
        .ok_or(Rejection::BadRequest)?;
    let mut parts = request_line.split(' ');
    let method = Method::from_bytes(parts.next().unwrap_or_default().as_bytes())
        .map_err(|_| Rejection::BadRequest)?;
    let target = parts
        .next()
        .filter(|target| {
            target.starts_with('/') && target.bytes().all(|b| b.is_ascii_graphic() && b != b'#')
        })
        .ok_or(Rejection::BadRequest)?;
    if parts.next() != Some("HTTP/1.1") || parts.next().is_some() {
        return Err(Rejection::BadRequest);
    }
    entry.method = method.to_string();
    entry.path = target.split('?').next().unwrap_or_default().to_owned();

    let mut length = None;
    let mut auth = None;
    let mut content_type = None;
    let mut expect_continue = false;
    for line in lines {
        let line = line.strip_suffix(b"\r").ok_or(Rejection::BadRequest)?;
        if line.is_empty() {
            break;
        }
        let colon = line
            .iter()
            .position(|b| *b == b':')
            .ok_or(Rejection::BadRequest)?;
        let name =
            header::HeaderName::from_bytes(&line[..colon]).map_err(|_| Rejection::BadRequest)?;
        let value = HeaderValue::from_bytes(line[colon + 1..].trim_ascii())
            .map_err(|_| Rejection::BadRequest)?;
        match name {
            header::TRANSFER_ENCODING => return Err(Rejection::LengthRequired),
            header::AUTHORIZATION if auth.is_none() => auth = Some(value),
            header::CONTENT_TYPE if content_type.is_none() => content_type = Some(value),
            header::CONTENT_LENGTH if length.is_none() => {
                let value = value.to_str().map_err(|_| Rejection::BadRequest)?;
                if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(Rejection::BadRequest);
                }
                length = Some(value.parse::<usize>().map_err(|_| Rejection::TooLarge)?);
            }
            header::AUTHORIZATION | header::CONTENT_TYPE | header::CONTENT_LENGTH => {
                return Err(Rejection::BadRequest);
            }
            header::EXPECT => {
                expect_continue = value.as_bytes().eq_ignore_ascii_case(b"100-continue")
            }
            _ => {}
        }
    }
    let length = length.unwrap_or_default();
    if length > MAX_BODY {
        return Err(Rejection::TooLarge);
    }
    let mut authorization = auth
        .filter(|value| matches_key(value.as_bytes(), authorization))
        .ok_or(Rejection::Unauthorized)?;
    authorization.set_sensitive(true);
    if !matches!(method, Method::GET | Method::POST) {
        return Err(Rejection::MethodNotAllowed);
    }
    if expect_continue && length > 0 {
        write.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await?;
    }
    let mut body = vec![0; length];
    read.read_exact(&mut body).await?;
    Ok(Request {
        method,
        target: target.to_owned(),
        authorization,
        content_type,
        body,
    })
}

async fn read_headers(read: &mut (impl AsyncBufRead + Unpin)) -> Result<Vec<u8>, Rejection> {
    let mut reader = read.take(MAX_HEADERS as u64);
    let mut headers = Vec::new();
    loop {
        let start = headers.len();
        if reader.read_until(b'\n', &mut headers).await? == 0 {
            return Err(if headers.is_empty() {
                Rejection::ClientGone
            } else {
                Rejection::BadRequest
            });
        }
        if headers[start..] == *b"\r\n" {
            return Ok(headers);
        }
        if headers.len() == MAX_HEADERS {
            return Err(Rejection::TooLarge);
        }
        if !headers[start..].ends_with(b"\r\n") {
            return Err(Rejection::BadRequest);
        }
    }
}

fn matches_key(actual: &[u8], expected: &[u8]) -> bool {
    actual.len() == expected.len()
        && actual
            .iter()
            .zip(expected)
            .fold(0, |diff, (a, b)| diff | (a ^ b))
            == 0
}

fn response_head(
    status: StatusCode,
    content_type: Option<&HeaderValue>,
    queue_ms: u128,
    chunked: bool,
) -> Vec<u8> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nConnection: close\r\nX-Mistl-Queue-Ms: {queue_ms}\r\n",
        status.as_u16(),
        status.canonical_reason().unwrap_or("")
    )
    .into_bytes();
    if let Some(value) = content_type {
        head.extend_from_slice(b"Content-Type: ");
        head.extend_from_slice(value.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    if chunked {
        head.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
    }
    head.extend_from_slice(b"\r\n");
    head
}

async fn send_error(
    write: &mut WriteHalf<'_>,
    entry: &mut Entry,
    status: StatusCode,
    code: &str,
    message: &str,
    outcome: Outcome,
) -> Outcome {
    let kind = if status.is_server_error() {
        "server_error"
    } else {
        "invalid_request_error"
    };
    let body = json!({"error": {"message": message, "type": kind, "code": code}}).to_string();
    let retry = if matches!(outcome, Outcome::QueueFull) {
        "Retry-After: 1\r\n"
    } else {
        ""
    };
    let response = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{retry}\r\n{body}",
        status.as_u16(),
        status.canonical_reason().unwrap_or(""),
        body.len()
    );
    entry.status = Some(status.as_u16());
    if write.write_all(response.as_bytes()).await.is_err() {
        Outcome::ClientGone
    } else {
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    const KEY: &str = "private-key";
    const TARGET: &str = "/v1/chat/completions?trace=private-query";
    const PROMPT: &str = r#"{"prompt":"private-prompt"}"#;

    #[tokio::test]
    async fn parses_http_and_enforces_request_limits() {
        let mut entry = Entry::new(1, 0);
        let authorization = format!("Bearer {KEY}");
        let start = format!("POST {TARGET} HTTP/1.1\r\n");
        let authorized = format!("{start}Authorization: {authorization}\r\n");
        let mut sink = tokio::io::sink();
        for (wire, expected) in [
            (format!("{start}\r\n"), Rejection::Unauthorized),
            (
                format!("{authorized}Transfer-Encoding: chunked\r\n\r\n"),
                Rejection::LengthRequired,
            ),
            (
                format!("{authorized}Content-Length: {}\r\n\r\n", MAX_BODY + 1),
                Rejection::TooLarge,
            ),
            (
                format!("{authorized}X-Test: {}\r\n\r\n", "x".repeat(MAX_HEADERS)),
                Rejection::TooLarge,
            ),
        ] {
            let result = read_request(
                &mut BufReader::new(wire.as_bytes()),
                &mut sink,
                authorization.as_bytes(),
                &mut entry,
            )
            .await;
            assert_eq!(result.err(), Some(expected));
        }
        let wire = format!(
            "{authorized}Content-Length: {}\r\n\r\n{PROMPT}",
            PROMPT.len()
        );
        let request = read_request(
            &mut BufReader::new(wire.as_bytes()),
            &mut sink,
            authorization.as_bytes(),
            &mut entry,
        )
        .await
        .unwrap();
        assert_eq!(request.target, TARGET);
        assert_eq!(request.body, PROMPT.as_bytes());
        assert_eq!(entry.path, "/v1/chat/completions");
    }

    struct Fixture {
        client: Client,
        url: String,
        state: Arc<State>,
        gate: Arc<Semaphore>,
        posts: Arc<AtomicUsize>,
        log: PathBuf,
        _tasks: JoinSet<Result<()>>,
        _root: cache::Scratch,
    }

    impl Fixture {
        async fn start() -> Self {
            let engine = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let root = cache::test_dir();
            let log = root.0.join("session.queue.log");
            let client = Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap();
            let endpoint = Endpoint {
                base_url: format!("http://{}/v1", engine.local_addr().unwrap()),
                api_key: KEY.into(),
                model: "test-model".into(),
            };
            let (proxy, endpoint) = Proxy::bind(
                endpoint,
                crate::engine::local_client().unwrap(),
                1,
                1,
                Duration::from_secs(1),
                &log,
            )
            .await
            .unwrap();
            let state = Arc::clone(&proxy.state);
            let gate = Arc::new(Semaphore::new(0));
            let posts = Arc::new(AtomicUsize::new(0));
            let mut tasks = JoinSet::new();
            tasks.spawn(proxy.run());
            let upstream_gate = Arc::clone(&gate);
            let upstream_posts = Arc::clone(&posts);
            tasks.spawn(async move {
                let mut connections = JoinSet::new();
                loop {
                    tokio::select! {
                        result = engine.accept() => {
                            let (socket, _) = result?;
                            connections.spawn(fake_engine(
                                socket, Arc::clone(&upstream_gate), Arc::clone(&upstream_posts)
                            ));
                        }
                        Some(result) = connections.join_next(), if !connections.is_empty() => result??,
                    }
                }
            });
            Self {
                client,
                url: endpoint.base_url.trim_end_matches("/v1").into(),
                state,
                gate,
                posts,
                log,
                _tasks: tasks,
                _root: root,
            }
        }

        async fn post(&self) -> reqwest::Response {
            self.post_request().send().await.unwrap()
        }

        fn post_request(&self) -> reqwest::RequestBuilder {
            self.client
                .post(format!("{}{TARGET}", self.url))
                .bearer_auth(KEY)
                .header(header::CONTENT_TYPE, "application/json")
                .body(PROMPT)
        }

        async fn wait_for_queue_to_fill(&self) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while self.state.queue.available_permits() != 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
        }

        fn log_entries(&self) -> Vec<Value> {
            let log = std::fs::read_to_string(&self.log).unwrap();
            for secret in [KEY, "private-prompt", "private-query", "private-answer"] {
                assert!(!log.contains(secret));
            }
            log.lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
    }

    async fn fake_engine(
        mut socket: TcpStream,
        gate: Arc<Semaphore>,
        posts: Arc<AtomicUsize>,
    ) -> Result<()> {
        let (read, mut write) = socket.split();
        let mut read = BufReader::new(read);
        let headers = String::from_utf8(read_headers(&mut read).await.unwrap()).unwrap();
        if headers.starts_with("GET /v1/models HTTP/1.1\r\n") {
            write
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await?;
            return Ok(());
        }
        assert!(headers.starts_with(&format!("POST {TARGET} HTTP/1.1\r\n")));
        assert!(headers.contains(&format!("authorization: Bearer {KEY}\r\n")));
        assert!(headers.contains("content-type: application/json\r\n"));
        let mut body = vec![0; PROMPT.len()];
        read.read_exact(&mut body).await?;
        assert_eq!(body, PROMPT.as_bytes());
        posts.fetch_add(1, Ordering::Relaxed);
        write.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 22\r\nConnection: close\r\n\r\ndata: ").await?;
        gate.acquire().await?.forget();
        write.write_all(b"private-answer\n\n").await?;
        Ok(())
    }

    #[tokio::test]
    async fn streams_admitted_posts_and_bounds_the_queue() {
        let fixture = Fixture::start().await;
        let mut first = fixture.post().await;
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(first.headers()["x-mistl-queue-ms"], "0");
        assert_eq!(first.headers()[header::CONTENT_TYPE], "text/event-stream");
        let mut first_chunk = Vec::new();
        while first_chunk.len() < b"data: ".len() {
            first_chunk.extend(first.chunk().await.unwrap().unwrap());
        }
        assert_eq!(first_chunk, b"data: ");

        let second = tokio::spawn(fixture.post_request().send());
        fixture.wait_for_queue_to_fill().await;
        let third = fixture.post().await;
        assert_eq!(third.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(third.headers()[header::RETRY_AFTER], "1");
        let full = third.json::<Value>().await.unwrap();
        assert_eq!(
            full["error"],
            json!({
                "message": "mistl lm: all 1 slots are busy and the queue of 1 is full; retry later",
                "type": "server_error",
                "code": "queue_full",
            })
        );

        let models = format!("{}/v1/models", fixture.url);
        let get = fixture
            .client
            .get(&models)
            .bearer_auth(KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(get.status(), StatusCode::OK);
        assert_eq!(get.text().await.unwrap(), "{}");
        let unauthorized = fixture.client.get(&models).send().await.unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(fixture.posts.load(Ordering::Relaxed), 1);

        tokio::time::sleep(Duration::from_millis(350)).await;
        fixture.gate.add_permits(2);
        assert_eq!(first.text().await.unwrap(), "private-answer\n\n");
        let second = second.await.unwrap().unwrap();
        assert_eq!(second.status(), StatusCode::OK);
        let waited = second.headers()["x-mistl-queue-ms"]
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert!(waited >= 250, "waited only {waited} ms");
        assert_eq!(second.text().await.unwrap(), "data: private-answer\n\n");
        assert_eq!(fixture.posts.load(Ordering::Relaxed), 2);

        let entries = fixture.log_entries();
        assert_eq!(entries.len(), 5);
        assert!(entries.iter().any(|entry| entry["outcome"] == "queue_full"
            && entry["waiting"] == 1
            && entry["path"] == "/v1/chat/completions"));
        assert!(entries.iter().any(|entry| entry["outcome"] == "ok"
            && entry["queue_ms"] == waited
            && entry["slots"] == 1));
    }

    #[tokio::test]
    async fn timed_out_post_is_never_forwarded() {
        let fixture = Fixture::start().await;
        let first = fixture.post().await;
        let queued = fixture.post().await;
        assert_eq!(queued.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            queued.json::<Value>().await.unwrap()["error"],
            json!({
                "message": "mistl lm: waited 1 s for a free slot (limit 1 s); the request was not started",
                "type": "server_error",
                "code": "queue_timeout",
            })
        );
        assert_eq!(fixture.state.queue.available_permits(), 1);
        fixture.gate.add_permits(1);
        assert_eq!(first.text().await.unwrap(), "data: private-answer\n\n");
        assert_eq!(fixture.posts.load(Ordering::Relaxed), 1);
        assert!(
            fixture
                .log_entries()
                .iter()
                .any(|entry| entry["outcome"] == "queue_timeout"
                    && entry["status"] == 503
                    && entry["run_ms"] == 0)
        );
    }
}
