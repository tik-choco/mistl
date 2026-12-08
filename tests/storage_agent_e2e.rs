//! End-to-end checks that cross feature boundaries, against the built `mistl`
//! and a loopback mock of an OpenAI-compatible endpoint: storage, the Agent and
//! inference keep working together across a daemon restart, and the `diag`
//! checks work on their own. Everything lives in a scratch directory: no test
//! addresses the default instance, the user's settings or a real model, and
//! P2P signaling stays on a closed loopback port.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const INSTANCE: &str = "e2e";
/// Model ID the mock serves; every request must name exactly this one.
const MODEL: &str = "e2e-mock";
const COMMAND_LIMIT: Duration = Duration::from_secs(120);
/// File names and a marker only that file contains. The mock answers only
/// after the markers of all requested files reached it.
const DOCUMENTS: [(&str, &str); 3] = [
    ("alpha.md", "marker-alpha-1f0c"),
    ("beta.md", "marker-beta-72be"),
    ("gamma.md", "marker-gamma-d943"),
];
/// The mock's first answer is stored as this file and read back later.
const RESULT: (&str, &str) = ("result.md", "marker-result-5a68");

#[test]
fn stored_files_and_agent_results_survive_a_daemon_restart() {
    if let Some(reason) = unsupported() {
        return eprintln!("SKIPPED: {reason}");
    }
    let model = MockModel::start().expect("bind the loopback mock model");
    let node = Node::new(&model.url);
    let docs = node.root.join("docs");
    let restored = node.root.join("restored");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::create_dir_all(&restored).unwrap();
    node.ok(&docs, &["daemon", "start"]);

    // Storing works before external connections are turned on.
    let mut stored = Vec::new();
    for (name, marker) in DOCUMENTS {
        std::fs::write(docs.join(name), format!("# {name}\n\n{marker}\n")).unwrap();
        stored.push((name, node.put(&docs, name)));
    }
    node.network_on();
    node.ok(&docs, &["ai", "serve", "start"]);

    let prompt = "Use read_file to read alpha.md, beta.md and gamma.md.";
    let result = node.ok(&docs, &["agent", "--approval", "ask", "-p", prompt]);
    assert!(result.contains(RESULT.1), "{result}\n{}", node.logs());
    std::fs::write(docs.join(RESULT.0), &result).unwrap();
    stored.push((RESULT.0, node.put(&docs, RESULT.0)));

    let pid = node.status()["pid"].clone();
    node.ok(&docs, &["daemon", "restart"]);
    assert_ne!(node.status()["pid"], pid, "the daemon did not restart");

    for (name, cid) in &stored {
        let output = restored.join(name);
        node.ok(
            &docs,
            &["store", "get", cid, "--output", output.to_str().unwrap()],
        );
        assert_eq!(
            std::fs::read(&output).unwrap(),
            std::fs::read(docs.join(name)).unwrap(),
            "{name}"
        );
    }
    let prompt = "Use read_file to read result.md and gamma.md.";
    let answer = node.ok(&restored, &["agent", "--approval", "ask", "-p", prompt]);
    assert!(answer.contains(RESULT.1), "{answer}\n{}", node.logs());

    let requests = model.requests();
    let answered: Vec<&Value> = requests.iter().filter(|r| r["reply"] == "answer").collect();
    assert_eq!(answered.len(), 2, "{requests:#?}");
    assert_eq!(
        answered[0]["verified"],
        json!(["alpha.md", "beta.md", "gamma.md"])
    );
    assert_eq!(answered[1]["verified"], json!(["result.md", "gamma.md"]));
    for request in &requests {
        assert!(
            request["kind"] == "models" || (request["kind"] == "chat" && request["model"] == MODEL),
            "unexpected request: {request}"
        );
    }
}

#[test]
fn diagnostics_check_one_feature_at_a_time() {
    if let Some(reason) = unsupported() {
        return eprintln!("SKIPPED: {reason}");
    }
    let model = MockModel::start().expect("bind the loopback mock model");
    let node = Node::new(&model.url);
    let cwd = node.root.clone();
    let check = |args: &[&str]| -> (bool, Value) {
        let (status, stdout, stderr) = node.run(&cwd, args);
        let result = serde_json::from_str(&stdout)
            .unwrap_or_else(|error| panic!("{args:?}: {error}\n{stdout}\n{stderr}"));
        (status.success(), result)
    };
    node.ok(&cwd, &["daemon", "start"]);

    // Storage needs neither external connections nor a model, and leaves no file.
    let (success, result) = check(&["diag", "storage"]);
    assert!(success && result["ok"] == true, "{result}");
    assert_eq!(check(&["store", "--json", "ls"]).1, json!([]));

    // AI reports why it cannot run instead of turning connections on.
    let (success, result) = check(&["diag", "ai"]);
    assert!(!success, "a failed check must fail the command");
    assert_eq!(result["reason"], "offline", "{result}");
    assert!(model.requests().is_empty());

    node.network_on();
    let (success, result) = check(&["diag", "ai"]);
    assert!(success && result["ok"] == true, "{result}\n{}", node.logs());
    let chats: Vec<Value> = model.requests();
    let chats: Vec<&Value> = chats.iter().filter(|r| r["kind"] == "chat").collect();
    assert_eq!(chats.len(), 1, "{chats:?}");
    assert_eq!(chats[0]["model"], MODEL);

    // A stopped model server fails the AI check only.
    drop(model);
    let (success, result) = check(&["diag", "ai"]);
    assert!(!success && result["reason"] == "failed", "{result}");
    assert!(check(&["diag", "storage"]).0);
}

/// Stable builds may register login autostart on first start; only a
/// development build is guaranteed to leave the user's session untouched.
fn unsupported() -> Option<String> {
    let channel = env!("MISTL_CHANNEL");
    (channel != "dev").then(|| format!("needs a dev-channel build; this one is {channel}"))
}

/// A loopback relay URL nobody listens on. Explicit seeds replace the public
/// relay list, so turning the network on reaches no public relay.
fn closed_loopback_relay() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("ws://127.0.0.1:{port}")
}

/// One isolated instance. Dropping it stops its daemon and removes its files.
struct Node {
    root: PathBuf,
}

impl Node {
    fn new(model_url: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("mistl-e2e-{}", uuid::Uuid::new_v4().simple()));
        let config = root.join("state/dev").join(INSTANCE).join("config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("config.toml"),
            format!(
                r#"[ai]
default_ref = {{ provider_id = "mock", model = "{MODEL}" }}
api_listen = "127.0.0.1:0"
[[ai.providers]]
id = "mock"
base_url = "{model_url}"
models = ["{MODEL}"]
[network]
signaling_relays = ["{relay}"]
[ui]
enabled = false
[web]
enabled = false
[update]
auto_check = false
auto_apply = false
auto_restart = false
"#,
                relay = closed_loopback_relay()
            ),
        )
        .unwrap();
        Self { root }
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mistl"));
        command
            .current_dir(cwd)
            .args(["--instance", INSTANCE, "--state-dir"])
            .arg(self.root.join("state"))
            .arg("--no-tray")
            .args(args)
            .stdin(Stdio::null());
        if cfg!(all(unix, not(target_os = "macos"))) {
            for name in [
                "XDG_CONFIG_HOME",
                "XDG_DATA_HOME",
                "XDG_CACHE_HOME",
                "XDG_STATE_HOME",
            ] {
                let dir = self.root.join("xdg").join(name.to_ascii_lowercase());
                std::fs::create_dir_all(&dir).unwrap();
                command.env(name, dir);
            }
        }
        command
    }

    /// Runs one command. Output goes to files, which a daemon started by the
    /// command cannot keep open against us the way it could a pipe.
    fn run(&self, cwd: &Path, args: &[&str]) -> (ExitStatus, String, String) {
        let output = self
            .root
            .join(format!("output-{}", uuid::Uuid::new_v4().simple()));
        let (out, err) = (output.with_extension("out"), output.with_extension("err"));
        let child = self
            .command(cwd, args)
            .stdout(std::fs::File::create(&out).unwrap())
            .stderr(std::fs::File::create(&err).unwrap())
            .spawn()
            .unwrap();
        let status = wait_or_kill(child, COMMAND_LIMIT);
        let read = |path| String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned();
        let (stdout, stderr) = (read(&out), read(&err));
        let status = status
            .unwrap_or_else(|| panic!("{args:?} timed out\n{stdout}\n{stderr}\n{}", self.logs()));
        (status, stdout, stderr)
    }

    fn ok(&self, cwd: &Path, args: &[&str]) -> String {
        let (status, stdout, stderr) = self.run(cwd, args);
        assert!(
            status.success(),
            "{args:?}: {status}\n{stdout}\n{stderr}\n{}",
            self.logs()
        );
        stdout
    }

    fn put(&self, cwd: &Path, name: &str) -> String {
        let cid = self.ok(cwd, &["store", "put", name]).trim().to_owned();
        assert!(
            cid.starts_with('b') && !cid.contains(char::is_whitespace),
            "{cid}"
        );
        cid
    }

    fn status(&self) -> Value {
        serde_json::from_str(&self.ok(&self.root, &["daemon", "status"])).unwrap()
    }

    /// Turning external connections on restarts the daemon.
    fn network_on(&self) {
        self.ok(&self.root, &["network", "on"]);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let (status, stdout, _) = self.run(&self.root, &["daemon", "status"]);
            let state: Value = serde_json::from_str(&stdout).unwrap_or_default();
            if status.success() && state["network"]["state"] == "on" {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "still off: {stdout}\n{}",
                self.logs()
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn logs(&self) -> String {
        daemon_logs(&self.root)
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let stop = self
            .command(&self.root, &["daemon", "stop"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(child) = stop {
            wait_or_kill(child, Duration::from_secs(30));
        }
        // The daemon may hold or write files briefly after it was told to stop.
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(250));
            if std::fs::remove_dir_all(&self.root).is_ok() || !self.root.exists() {
                return;
            }
        }
        eprintln!("could not remove {}", self.root.display());
    }
}

fn wait_or_kill(mut child: Child, limit: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Tails of the daemon logs for failure messages.
fn daemon_logs(root: &Path) -> String {
    let mut out = String::new();
    let mut pending = vec![root.join("state")];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "log") {
                let text =
                    String::from_utf8_lossy(&std::fs::read(&path).unwrap_or_default()).into_owned();
                let lines: Vec<&str> = text.lines().collect();
                let tail = &lines[lines.len().saturating_sub(60)..];
                out.push_str(&format!("== {}\n{}\n", path.display(), tail.join("\n")));
            }
        }
    }
    out
}

/// A loopback OpenAI-compatible endpoint. It lists one model, answers the
/// first chat turn with `read_file` calls for the Markdown files named in the
/// prompt, and answers only after the tool results contain those files. A
/// prompt that names no file gets a plain reply.
struct MockModel {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MockModel {
    fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let url = format!("http://{}/v1", listener.local_addr()?);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (requests, stop) = (requests.clone(), stop.clone());
            std::thread::spawn(move || accept_loop(listener, requests, stop))
        };
        Ok(Self {
            url,
            requests,
            stop,
            thread: Some(thread),
        })
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for MockModel {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn accept_loop(listener: TcpListener, requests: Arc<Mutex<Vec<Value>>>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let requests = requests.clone();
                std::thread::spawn(move || {
                    if let Err(error) = respond(stream, &requests) {
                        let record = json!({"kind": "error", "error": error.to_string()});
                        requests.lock().unwrap().push(record);
                    }
                });
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => {
                let record = json!({"kind": "error", "error": error.to_string()});
                requests.lock().unwrap().push(record);
                return;
            }
        }
    }
}

fn respond(stream: TcpStream, requests: &Mutex<Vec<Value>>) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut length = 0usize;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 || line.trim_end().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length.min(8 << 20)];
    reader.read_exact(&mut body)?;
    let (status, record, reply) = route(&method, &path, &body);
    requests.lock().unwrap().push(record);
    let reply = reply.to_string();
    let mut stream = stream;
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    )?;
    stream.flush()
}

/// Returns the status line, a record for the test, and the response body.
fn route(method: &str, path: &str, body: &[u8]) -> (&'static str, Value, Value) {
    let path = path.split('?').next().unwrap_or_default();
    if method == "GET" && path.ends_with("/models") {
        let models = json!({
            "object": "list",
            "data": [{"id": MODEL, "object": "model", "owned_by": "e2e-test"}],
        });
        return ("200 OK", json!({"kind": "models"}), models);
    }
    if method == "POST" && path.ends_with("/chat/completions") {
        let Ok(request) = serde_json::from_slice::<Value>(body) else {
            let error = json!({"error": {"message": "invalid JSON"}});
            return ("400 Bad Request", json!({"kind": "invalid"}), error);
        };
        let (message, record) = chat_reply(&request);
        let finish = if message["tool_calls"].is_array() {
            "tool_calls"
        } else {
            "stop"
        };
        let completion = json!({
            "id": "chatcmpl-e2e",
            "object": "chat.completion",
            "created": 0,
            "model": MODEL,
            "choices": [{"index": 0, "message": message, "finish_reason": finish}],
        });
        return ("200 OK", record, completion);
    }
    let record = json!({"kind": "unexpected", "method": method, "path": path});
    let error = json!({"error": {"message": "not found"}});
    ("404 Not Found", record, error)
}

fn chat_reply(request: &Value) -> (Value, Value) {
    let messages = request["messages"].as_array().cloned().unwrap_or_default();
    let user = messages.iter().rposition(|m| m["role"] == "user");
    let prompt = user
        .map(|i| content_text(&messages[i]["content"]))
        .unwrap_or_default();
    let later = user.map_or(&[][..], |i| &messages[i + 1..]);
    let results: Vec<(String, String)> = later
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| {
            let id = m["tool_call_id"].as_str().unwrap_or_default().to_owned();
            (id, content_text(&m["content"]))
        })
        .collect();
    let offers_read_file = request["tools"]
        .as_array()
        .is_some_and(|tools| tools.iter().any(|t| t["function"]["name"] == "read_file"));
    let requested = markdown_names(&prompt);
    let mut record = json!({
        "kind": "chat",
        "model": request["model"],
        "prompt": prompt,
        "offers_read_file": offers_read_file,
        "requested": requested,
    });
    if results.is_empty() {
        if requested.is_empty() {
            record["reply"] = json!("plain");
            return (json!({"role": "assistant", "content": "OK"}), record);
        }
        if !offers_read_file {
            record["reply"] = json!("refused");
            let text = "The mock model expected the read_file tool.";
            return (json!({"role": "assistant", "content": text}), record);
        }
        let calls: Vec<Value> = requested
            .iter()
            .enumerate()
            .map(|(i, name)| {
                json!({
                    "id": format!("call_{i}_{name}"),
                    "type": "function",
                    "function": {"name": "read_file", "arguments": json!({"path": name}).to_string()},
                })
            })
            .collect();
        record["reply"] = json!("tool_calls");
        let message = json!({"role": "assistant", "content": null, "tool_calls": calls});
        return (message, record);
    }
    let verified: Vec<&str> = results
        .iter()
        .filter_map(|(id, content)| {
            let name = id.splitn(3, '_').nth(2)?;
            let (name, evidence) = DOCUMENTS
                .iter()
                .chain([&RESULT])
                .find(|(file, _)| *file == name)?;
            content.contains(evidence).then_some(*name)
        })
        .collect();
    record["verified"] = json!(verified);
    let missing: Vec<&String> = requested
        .iter()
        .filter(|name| !verified.contains(&name.as_str()))
        .collect();
    let content = if !missing.is_empty() {
        record["reply"] = json!("missing");
        format!("MOCK: the tool results did not contain {missing:?}")
    } else {
        record["reply"] = json!("answer");
        format!("Read {} files. {}", verified.len(), RESULT.1)
    };
    (json!({"role": "assistant", "content": content}), record)
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// `*.md` file names in a prompt, in order, without duplicates.
fn markdown_names(prompt: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for word in prompt.split_whitespace() {
        let word = word.trim_matches(|c: char| matches!(c, ',' | '.' | ';' | ':' | '\'' | '"'));
        let plain = word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if plain && word.ends_with(".md") && !names.iter().any(|name| name == word) {
            names.push(word.to_owned());
        }
    }
    names
}
