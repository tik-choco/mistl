use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;
use tokio::time::timeout;

use super::{Link, State, install};
use crate::{board, companion, daemon::AppState, web::auth::ct_eq};

const HEAD_LIMIT: u64 = 16 * 1024;
const BODY_LIMIT: usize = 64 * 1024;
// A 15,000-byte reply can take up to 90,000 bytes in JSON.
const TALK_BODY_LIMIT: usize = 96 * 1024;
const MAX_SETTLED: usize = 1000;
/// Asking another daemon for a task can take 15 seconds; the guest waits 60.
const CLAIM_TIME: Duration = Duration::from_secs(35);

pub(super) struct Bridge {
    dir: PathBuf,
    token: String,
    settings: Mutex<State>,
    app: Arc<AppState>,
}

struct Request {
    method: String,
    path: String,
    body: Vec<u8>,
}

async fn read_request(stream: impl AsyncRead + Unpin, token: &str) -> Result<Request, StatusCode> {
    let bad = StatusCode::BAD_REQUEST;
    let mut reader = BufReader::new(stream).take(HEAD_LIMIT);
    let mut head = String::new();
    loop {
        if reader.read_line(&mut head).await.map_err(|_| bad)? == 0 {
            return Err(if reader.limit() == 0 {
                StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE
            } else {
                bad
            });
        }
        if head.ends_with("\r\n\r\n") || head.ends_with("\n\n") {
            break;
        }
    }
    let mut lines = head.lines();
    let mut parts = lines.next().ok_or(bad)?.split_ascii_whitespace();
    let method = parts.next().ok_or(bad)?.to_owned();
    let path = parts.next().ok_or(bad)?.to_owned();
    if parts.next() != Some("HTTP/1.1") || parts.next().is_some() {
        return Err(bad);
    }
    let mut auth = None;
    let mut origin = false;
    let mut length = None;
    for line in lines.filter(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':').ok_or(bad)?;
        match name.trim().to_ascii_lowercase().as_str() {
            "authorization" => {
                if auth.replace(value.trim()).is_some() {
                    return Err(StatusCode::UNAUTHORIZED);
                }
            }
            "origin" => origin = true,
            "content-length" if length.is_none() => {
                length = Some(value.trim().parse::<usize>().map_err(|_| bad)?)
            }
            "content-length" | "transfer-encoding" => return Err(bad),
            _ => {}
        }
    }
    let bearer = auth
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if !ct_eq(bearer.as_bytes(), token.as_bytes()) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if origin {
        return Err(StatusCode::FORBIDDEN);
    }
    let length = length.unwrap_or(0);
    let limit = if path == "/talk/done" {
        TALK_BODY_LIMIT
    } else {
        BODY_LIMIT
    };
    if length > limit {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let mut body = vec![0; length];
    reader
        .into_inner()
        .read_exact(&mut body)
        .await
        .map_err(|_| bad)?;
    Ok(Request { method, path, body })
}

enum Reply {
    Json(StatusCode, Value),
    File(tokio::fs::File),
    Package(reqwest::Response, u64),
}

impl Reply {
    fn error(code: StatusCode) -> Self {
        Self::Json(
            code,
            json!({"error":code.canonical_reason().unwrap_or("Request failed")}),
        )
    }

    async fn send(self, mut stream: impl AsyncWrite + Unpin) -> Result<()> {
        async fn header(
            stream: &mut (impl AsyncWrite + Unpin),
            code: StatusCode,
            mime: &str,
            len: u64,
        ) -> Result<()> {
            let head = format!(
                "HTTP/1.1 {code}\r\nContent-Type: {mime}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(head.as_bytes()).await?;
            Ok(())
        }
        match self {
            Self::Json(code, body) => {
                let body = serde_json::to_vec(&body)?;
                header(&mut stream, code, "application/json", body.len() as u64).await?;
                stream.write_all(&body).await?;
            }
            Self::File(mut file) => {
                header(
                    &mut stream,
                    StatusCode::OK,
                    "application/octet-stream",
                    file.metadata().await?.len(),
                )
                .await?;
                tokio::io::copy(&mut file, &mut stream).await?;
            }
            Self::Package(mut response, len) => {
                header(&mut stream, StatusCode::OK, "application/octet-stream", len).await?;
                while let Some(chunk) = response.chunk().await? {
                    stream.write_all(&chunk).await?;
                }
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct Report {
    phase: String,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct Settlement {
    id: String,
    body: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TalkNext {}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum TalkDone {
    Reply { id: String, reply: String },
    Failed { id: String, error: String },
}

fn truncate(mut text: String, max: usize) -> String {
    text.truncate(text.floor_char_boundary(max));
    text
}

fn conflict(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    [
        "task is not claimed by ",
        "task is already done by ",
        "task is claimed by ",
        "no post with id ",
        "missing task",
        "no such task",
    ]
    .iter()
    .any(|prefix| message.starts_with(prefix))
}

impl Bridge {
    pub(super) fn new(dir: PathBuf, settings: State, app: Arc<AppState>) -> Self {
        Self {
            dir,
            token: settings.bridge_token.clone(),
            settings: Mutex::new(settings),
            app,
        }
    }

    fn vm_id(&self) -> Result<&str> {
        self.dir
            .file_name()
            .and_then(|name| name.to_str())
            .context("invalid VM directory")
    }

    pub(super) async fn handle(
        &self,
        mut stream: impl AsyncRead + AsyncWrite + Unpin,
        link: &Link,
    ) -> Result<()> {
        let reply = match timeout(
            Duration::from_secs(15),
            read_request(&mut stream, &self.token),
        )
        .await
        {
            Err(_) => Reply::error(StatusCode::REQUEST_TIMEOUT),
            Ok(Err(code)) => Reply::error(code),
            Ok(Ok(request)) => {
                link.seen();
                match self.route(request).await {
                    Ok(reply) => reply,
                    Err(error) => {
                        let code = if conflict(&error) {
                            StatusCode::CONFLICT
                        } else {
                            StatusCode::SERVICE_UNAVAILABLE
                        };
                        let message = self.settings.lock().await.redact(&error.to_string());
                        Reply::Json(code, json!({"error":message}))
                    }
                }
            }
        };
        timeout(Duration::from_secs(300), reply.send(stream)).await?
    }

    async fn route(&self, request: Request) -> Result<Reply> {
        let ok = || Reply::Json(StatusCode::OK, json!({"ok":true}));
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", path) if path.starts_with("/install/") => {
                if self.settings.lock().await.installed {
                    return Ok(Reply::error(StatusCode::FORBIDDEN));
                }
                if path == "/install/node.tar.xz" {
                    self.app.network.require_online()?;
                    return Ok(Reply::File(install::node(&self.dir).await?));
                }
                let Some(url) = path
                    .strip_prefix("/install/npm/")
                    .and_then(install::npm_url)
                else {
                    return Ok(Reply::error(StatusCode::NOT_FOUND));
                };
                self.app.network.require_online()?;
                let response = install::fetch(url).await?;
                match response.content_length() {
                    Some(len) => Ok(Reply::Package(response, len)),
                    None => Ok(Reply::File(install::spool(&self.dir, response).await?)),
                }
            }
            ("POST", "/status") => {
                let Ok(Report { phase, message }) = serde_json::from_slice(&request.body) else {
                    return Ok(Reply::error(StatusCode::BAD_REQUEST));
                };
                if !matches!(
                    phase.as_str(),
                    "installing" | "starting" | "ready" | "waiting" | "working" | "error"
                ) {
                    return Ok(Reply::error(StatusCode::BAD_REQUEST));
                }
                let mut s = self.settings.lock().await;
                let clean: String = message.chars().filter(|c| !c.is_control()).collect();
                let message: String = s.redact(&clean).chars().take(500).collect();
                if s.phase != phase || s.message != message {
                    let next = State {
                        installed: s.installed || phase == "ready",
                        phase,
                        message,
                        updated_at: chrono::Utc::now().to_rfc3339(),
                        ..s.clone()
                    };
                    next.save(&self.dir)?;
                    *s = next;
                }
                Ok(ok())
            }
            ("POST", "/board/next") => {
                if let (Ok(id), Ok(service)) = (self.vm_id(), companion::service(&self.app).await) {
                    let _ = service.reconcile_vm(id).await;
                }
                let mut s = self.settings.lock().await;
                let agent = self.session(&mut s).await?;
                let channel = s.board.clone();
                let candidates = board::service(&self.app)
                    .await?
                    .with(move |b| b.worker_tasks(&channel, &agent, board::now_ms()))
                    .await?;
                let started = Instant::now();
                let mut problem = None;
                for (id, resumed) in candidates {
                    if s.settled.contains(&id) {
                        continue;
                    }
                    if started.elapsed() > CLAIM_TIME {
                        break;
                    }
                    match self
                        .call(
                            "board.task.claim",
                            json!({"token":s.session, "id":id, "lease_minutes":60}),
                        )
                        .await
                    {
                        Ok(task) => {
                            return Ok(Reply::Json(
                                StatusCode::OK,
                                json!({
                                    "task":{"id":id, "body":task["body"], "author":task["author"]}, "resumed":resumed
                                }),
                            ));
                        }
                        Err(error) if conflict(&error) => continue,
                        // One unreachable daemon must not hold up the others' tasks.
                        Err(error) => problem = Some(s.redact(&format!("Task {id}: {error}"))),
                    }
                }
                Ok(Reply::Json(
                    StatusCode::OK,
                    json!({"task":null, "problem":problem}),
                ))
            }
            ("POST", path @ ("/board/done" | "/board/release")) => {
                let Ok(Settlement { id, body }) = serde_json::from_slice(&request.body) else {
                    return Ok(Reply::error(StatusCode::BAD_REQUEST));
                };
                let mut s = self.settings.lock().await;
                let channel = s.board.clone();
                let task = id.clone();
                if !board::service(&self.app)
                    .await?
                    .with(move |b| b.has_task(&channel, &task))
                    .await?
                {
                    return Ok(Reply::error(StatusCode::NOT_FOUND));
                }
                let agent = self.session(&mut s).await?;
                let body = s.redact(&body);
                let args = json!({"id":id, "token":s.session, "body":body});
                if path == "/board/done" {
                    self.call("board.task.done", args).await?;
                } else {
                    let task = id.clone();
                    if !body.trim().is_empty()
                        && board::service(&self.app)
                            .await?
                            .with(move |b| b.needs_release_reply(&task, &agent, &body))
                            .await??
                    {
                        self.call("board.reply", args).await?;
                    }
                    self.call("board.task.release", json!({"id":id, "token":s.session}))
                        .await?;
                }
                if !s.settled.contains(&id) {
                    let mut next = s.clone();
                    next.settled.push(id);
                    let excess = next.settled.len().saturating_sub(MAX_SETTLED);
                    next.settled.drain(..excess);
                    next.save(&self.dir)?;
                    *s = next;
                }
                Ok(ok())
            }
            ("POST", "/talk/next") => {
                if serde_json::from_slice::<TalkNext>(&request.body).is_err() {
                    return Ok(Reply::error(StatusCode::BAD_REQUEST));
                }
                let service = companion::service(&self.app).await?;
                let turn = service.talk_next(self.vm_id()?).await?;
                Ok(Reply::Json(StatusCode::OK, json!({"turn":turn})))
            }
            ("POST", "/talk/done") => {
                let Ok(done) = serde_json::from_slice(&request.body) else {
                    return Ok(Reply::error(StatusCode::BAD_REQUEST));
                };
                let (id, result) = {
                    let s = self.settings.lock().await;
                    match done {
                        TalkDone::Reply { id, reply } => {
                            (id, Ok(truncate(s.redact(&reply), 15_000)))
                        }
                        TalkDone::Failed { id, error } => {
                            (id, Err(truncate(s.redact(&error), 500)))
                        }
                    }
                };
                let service = companion::service(&self.app).await?;
                if service.talk_done(self.vm_id()?, id, result).await? {
                    Ok(ok())
                } else {
                    Ok(Reply::error(StatusCode::CONFLICT))
                }
            }
            _ => Ok(Reply::error(StatusCode::NOT_FOUND)),
        }
    }

    async fn call(&self, cmd: &str, args: Value) -> Result<Value> {
        board::handle(cmd, args, &self.app).await
    }

    async fn session(&self, s: &mut State) -> Result<String> {
        let who = match self
            .call("board.agent.whoami", json!({"token":s.session}))
            .await
        {
            Ok(who) if who["name"] == s.agent => who,
            _ => {
                let registration = self
                    .call(
                        "board.agent.register",
                        json!({"name":s.agent,"key":s.agent_key}),
                    )
                    .await?;
                let session = registration["token"]
                    .as_str()
                    .context("missing board session")?
                    .to_owned();
                let next = State {
                    session,
                    ..s.clone()
                };
                next.save(&self.dir)?;
                *s = next;
                registration
            }
        };
        Ok(who["agent_id"]
            .as_str()
            .context("missing board agent id")?
            .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::companion::tests::{Fixture, TURN};
    use crate::vm::template::sample;

    struct Guest {
        bridge: Bridge,
        link: Link,
    }

    impl Guest {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("mistl-bridge-{}", board::fresh_id()));
            let settings = sample();
            settings.save(&dir).unwrap();
            Self {
                bridge: Bridge::new(dir, settings, AppState::for_test()),
                link: Link::default(),
            }
        }

        async fn send(&self, headers: &str, body: &str) -> (u16, Value) {
            let request = format!("{headers}\r\n\r\n{body}");
            let (mut socket, incoming) = tokio::io::duplex(BODY_LIMIT);
            let client = async {
                socket.write_all(request.as_bytes()).await.unwrap();
                let mut response = String::new();
                socket.read_to_string(&mut response).await.unwrap();
                response
            };
            let (result, response) = tokio::join!(self.bridge.handle(incoming, &self.link), client);
            result.unwrap();
            let (head, data) = response.split_once("\r\n\r\n").unwrap();
            assert!(head.contains("Connection: close"));
            assert!(head.contains(&format!("Content-Length: {}", data.len())));
            (
                head.split_whitespace().nth(1).unwrap().parse().unwrap(),
                serde_json::from_str(data).unwrap(),
            )
        }

        async fn request(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
            let body = body.to_string();
            self.send(
                &format!(
                    "{method} {path} HTTP/1.1\r\nAuthorization: Bearer {}\r\nContent-Length: {}",
                    self.bridge.token,
                    body.len()
                ),
                &body,
            )
            .await
        }

        async fn post(&self, path: &str, body: Value, code: u16) -> Value {
            let (status, answer) = self.request("POST", path, body).await;
            assert_eq!(status, code, "{path} {answer}");
            answer
        }
    }

    impl Drop for Guest {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.bridge.dir);
        }
    }

    #[tokio::test]
    async fn companion_conversation_goes_only_to_its_vm_and_is_delivered_once() {
        let f = Fixture::new().await;
        let dir = f.vm_dir();
        let guest = Guest {
            bridge: Bridge::new(dir.clone(), State::load(&dir).unwrap(), f.app.clone()),
            link: Link::default(),
        };
        let mut wrong = Guest::new();
        wrong.bridge.app = f.app.clone();
        guest
            .post("/talk/next", json!({"companion":f.id}), 400)
            .await;
        let caller = f
            .app
            .companion
            .get()
            .unwrap()
            .authenticate(&f.desk)
            .await
            .ok()
            .unwrap();
        f.app
            .companion
            .get()
            .unwrap()
            .http_post(caller, "control", br#"{"action":"take"}"#, &f.app)
            .await
            .ok()
            .unwrap();

        let (received, waiting) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                guest.post("/talk/next", json!({}), 200),
                f.say(TURN, "Hello!")
            )
        })
        .await
        .unwrap();
        assert_eq!(waiting["conversation"][0]["state"], "waiting");
        assert_eq!(
            received,
            json!({
                "turn":{"id":TURN,"text":"Hello!", "session":format!("companion-{}", f.id)}
            })
        );
        assert_eq!(
            f.state(&f.desk).await["conversation"][0]["state"],
            "working"
        );
        wrong
            .post("/talk/done", json!({"id":TURN,"reply":"wrong VM"}), 409)
            .await;
        guest
            .post(
                "/talk/done",
                json!({"id":TURN,"reply":"both","error":"both"}),
                400,
            )
            .await;

        let reply = format!("{}{}", guest.bridge.token, "試".repeat(5001));
        guest
            .post("/talk/done", json!({"id":TURN,"reply":reply}), 200)
            .await;
        guest
            .post("/talk/done", json!({"id":TURN,"reply":reply}), 409)
            .await;
        let state = f.state(&f.desk).await;
        let saved = &state["conversation"][0];
        assert_eq!(saved["state"], "done");
        let reply = saved["reply"].as_str().unwrap();
        assert!(reply.starts_with("[redacted]試"));
        assert!(reply.len() <= 15_000 && reply.len() >= 14_998);

        let lost = "b91e3b3d-bcc3-4ad2-8755-64bd38a28901";
        f.say(lost, "One more").await;
        assert_eq!(
            guest.post("/talk/next", json!({}), 200).await["turn"]["id"],
            lost
        );
        assert_eq!(
            guest.post("/talk/next", json!({}), 200).await,
            json!({"turn":null})
        );
        guest
            .post("/talk/done", json!({"id":lost,"reply":"late"}), 409)
            .await;
        let after = f.state(&f.desk).await;
        assert_eq!(after["conversation"][1]["state"], "failed");
        assert_eq!(
            after["conversation"][1]["error"],
            "the VM stopped while answering"
        );
        assert_eq!(f.board_len().await, 0);
    }

    #[tokio::test]
    async fn requires_bearer_denies_origin_and_bounds_requests() {
        let guest = Guest::new();
        let line = "POST /status HTTP/1.1";
        assert_eq!(guest.send(line, "").await.0, 401);
        assert_eq!(
            guest
                .send(&format!("{line}\r\nAuthorization: Bearer wrong"), "")
                .await
                .0,
            401
        );
        let head = format!("{line}\r\naUThoriZation: Bearer {}", guest.bridge.token);
        for (header, expected) in [
            ("oRigin: https://example.test", 403),
            ("Origin:", 403),
            ("Authorization: Bearer duplicate", 401),
            ("Content-Length: 65537", 413),
            ("Transfer-Encoding: chunked", 400),
        ] {
            assert_eq!(
                guest.send(&format!("{head}\r\n{header}"), "").await.0,
                expected
            );
        }
        let padded = format!(
            "{head}\r\nX-Pad: {}",
            "x".repeat(HEAD_LIMIT as usize - head.len() - 12)
        );
        assert_eq!(guest.send(&padded, "").await.0, 431);
        assert_eq!(guest.link.status().0, "connecting");
        guest.post("/status", json!({"phase":"other"}), 400).await;
        assert_eq!(guest.link.status().0, "connected");
    }

    #[tokio::test]
    async fn status_changes_are_persistent_and_installation_closes_permanently() {
        let mut guest = Guest::new();
        assert_eq!(
            guest
                .request("GET", "/install/npm/not-listed.tgz", Value::Null)
                .await
                .0,
            404
        );
        let report = json!({"phase":"ready","message":format!("ok\r\n{}{}", guest.bridge.token, "試".repeat(600))});
        assert_eq!(
            guest.post("/status", report.clone(), 200).await,
            json!({"ok":true})
        );
        let saved = State::load(&guest.bridge.dir).unwrap();
        assert!(saved.installed);
        assert_eq!(saved.message.chars().count(), 500);
        assert!(saved.message.starts_with("ok[redacted]"));
        guest.post("/status", report, 200).await;
        assert_eq!(
            State::load(&guest.bridge.dir).unwrap().updated_at,
            saved.updated_at
        );
        guest.post("/status", json!({"phase":"working"}), 200).await;
        let dir = guest.bridge.dir.clone();
        let saved = State::load(&dir).unwrap();
        assert!(saved.installed);
        assert_eq!(saved.phase, "working");
        guest.bridge = Bridge::new(dir, saved, AppState::for_test());
        for path in ["/install/node.tar.xz", "/install/npm/anything"] {
            assert_eq!(guest.request("GET", path, Value::Null).await.0, 403);
        }
    }

    #[tokio::test]
    async fn board_is_channel_bound_and_recovers_sessions() {
        let guest = Guest::new();
        let before = State::load(&guest.bridge.dir).unwrap();
        let service = board::service(&guest.bridge.app).await.unwrap();
        let author = service.agent_for_test("author").await;
        guest
            .bridge
            .call(
                "board.agent.register",
                json!({"name":before.agent, "key":before.agent_key}),
            )
            .await
            .unwrap();
        let other = service
            .post_for_test(&author, "elsewhere", "secret", true)
            .await;
        let post = service.post_for_test(&author, "jobs", "note", false).await;
        let first = service.post_for_test(&author, "jobs", "first", true).await;
        let second = service.post_for_test(&author, "jobs", "second", true).await;
        let next = guest.post("/board/next", json!({}), 200).await;
        assert_eq!(
            next,
            json!({"task":{"id":first,"body":"first","author":"author"},"resumed":false})
        );
        let saved = State::load(&guest.bridge.dir).unwrap();
        assert!(saved.session != before.session);
        assert_eq!(saved.agent, before.agent);
        let tasks = guest
            .bridge
            .call("board.task.ls", json!({"channel":"jobs"}))
            .await
            .unwrap();
        assert!(tasks["tasks"][0]["until_ms"].as_u64().unwrap() >= board::now_ms() + 3_590_000);
        let resumed = guest
            .post("/board/next", json!({"channel":"elsewhere"}), 200)
            .await;
        assert_eq!(resumed["task"], next["task"]);
        assert_eq!(resumed["resumed"], true);
        for path in ["/board/done", "/board/release"] {
            for id in [&other, &post, &first[..12], &"f".repeat(32)] {
                guest.post(path, json!({"id":id,"body":"no"}), 404).await;
            }
        }
        guest
            .post("/board/done", json!({"id":second,"body":"unclaimed"}), 409)
            .await;
        guest
            .post(
                "/board/release",
                json!({"id": first,"body":"interrupted"}),
                200,
            )
            .await;
        guest
            .post(
                "/board/release",
                json!({"id":first,"body":"interrupted"}),
                409,
            )
            .await;
        let thread = guest
            .bridge
            .call("board.read", json!({"id":first}))
            .await
            .unwrap();
        let posts = thread["posts"].as_array().unwrap();
        assert_eq!(
            posts.iter().filter(|p| p["body"] == "interrupted").count(),
            1
        );
        assert_eq!(posts[posts.len() - 2]["body"], "interrupted");
        assert_eq!(posts.last().unwrap()["kind"], "release");
        let next = guest.post("/board/next", json!({}), 200).await;
        assert_eq!(next["task"]["id"], second);
        guest
            .post(
                "/board/done",
                json!({"id":second,"body":"x".repeat(17000)}),
                503,
            )
            .await;
        for _ in 0..2 {
            guest
                .post("/board/done", json!({"id":second,"body":"answer"}), 200)
                .await;
        }
        assert_eq!(
            guest.post("/board/next", json!({}), 200).await,
            json!({"task":null, "problem":null})
        );
        assert_eq!(
            State::load(&guest.bridge.dir).unwrap().settled,
            [first, second]
        );
        assert_eq!(
            guest
                .bridge
                .call("board.read", json!({"id":other}))
                .await
                .unwrap()["posts"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
}
