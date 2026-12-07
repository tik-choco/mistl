//! The first-run scripts: their input checks, and a full walkthrough of each
//! script against the built `mistl` and a loopback mock of an
//! OpenAI-compatible endpoint. The walkthrough only uses a scratch directory:
//! it never addresses the default instance, the user's settings or a real
//! model, and it keeps P2P signaling on a closed loopback port.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

fn check_missing_settings(interpreter: &str, args: &[&str], optional: bool) {
    for (url, expected) in [
        (None, "Set MISTL_FIRST_RUN_BASE_URL"),
        (
            Some("http://127.0.0.1:11434/v1"),
            "Set MISTL_FIRST_RUN_MODEL",
        ),
    ] {
        let mut command = Command::new(interpreter);
        command
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args(args)
            .stdin(Stdio::null())
            .env_remove("MISTL_FIRST_RUN_BASE_URL")
            .env_remove("MISTL_FIRST_RUN_MODEL")
            .env_remove("MISTL_FIRST_RUN_API_KEY");
        if let Some(url) = url {
            command.env("MISTL_FIRST_RUN_BASE_URL", url);
        }
        let output = match command.output() {
            Ok(output) => output,
            Err(error) if optional && error.kind() == ErrorKind::NotFound => {
                report(&format!(
                    "SKIPPED powershell input check: {interpreter} is not installed"
                ));
                return;
            }
            Err(error) => panic!("start {interpreter}: {error}"),
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "{interpreter} accepted missing settings"
        );
        assert!(
            output.stdout.is_empty(),
            "{interpreter} began the walkthrough"
        );
        assert!(stderr.contains(expected), "{interpreter}: {stderr}");
    }
}

#[cfg(unix)]
#[test]
fn sh_requires_an_endpoint_and_model_before_starting() {
    check_missing_settings("sh", &["scripts/first-run.sh"], false);
}

#[test]
fn powershell_requires_an_endpoint_and_model_before_starting() {
    check_missing_settings("pwsh", &PWSH_ARGS, true);
}

const PWSH_ARGS: [&str; 4] = [
    "-NoProfile",
    "-NonInteractive",
    "-File",
    "scripts/first-run.ps1",
];

/// Model ID the mock serves; the walkthrough must send exactly this one.
const MODEL: &str = "first-run-mock";
/// Upper bound for one whole script run, cleanup excluded.
const WALKTHROUGH_LIMIT: Duration = Duration::from_secs(300);
/// Only weekend-plan.md says this, so an answer can quote it only after the
/// file content reached the model.
const SATURDAY: &str = "first half hour on Saturday for the desk garden labels";
/// The mock's summary carries this; the follow-up must read it back from
/// the restored summary.md.
const SUMMARY_MARKER: &str = "Mock summary of the fictional notes";
/// Text that only the named file contains. A tool result that includes it
/// proves the file itself was read and sent to the model.
const EVIDENCE: [(&str, &str); 4] = [
    ("desk-garden.md", "paper mint"),
    ("reading-corner.md", "cardboard shelf"),
    ("weekend-plan.md", SATURDAY),
    ("summary.md", SUMMARY_MARKER),
];
const NOTES: [&str; 3] = ["desk-garden.md", "reading-corner.md", "weekend-plan.md"];

/// Writes to the real stderr, past libtest's capture, so skip reasons and
/// stage timings show up for passing tests too.
fn report(text: &str) {
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{text}");
}

#[cfg(unix)]
#[test]
fn sh_walkthrough_stores_summarizes_restores_and_asks_again() {
    const TEST: &str = "sh walkthrough";
    if let Some(reason) = walkthrough_unsupported() {
        return report(&format!("SKIPPED {TEST}: {reason}"));
    }
    match Command::new("python3").arg("--version").output() {
        Ok(output) if output.status.success() => {}
        _ => return report(&format!("SKIPPED {TEST}: python3 is not available")),
    }
    run_walkthrough(TEST, "sh", &["scripts/first-run.sh"]);
}

#[test]
fn powershell_walkthrough_stores_summarizes_restores_and_asks_again() {
    const TEST: &str = "powershell walkthrough";
    if let Some(reason) = walkthrough_unsupported() {
        return report(&format!("SKIPPED {TEST}: {reason}"));
    }
    let version = Command::new("pwsh")
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg("$PSVersionTable.PSVersion.ToString()")
        .stdin(Stdio::null())
        .output();
    let version = match version {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }
        Ok(_) => return report(&format!("SKIPPED {TEST}: pwsh did not report a version")),
        Err(_) => return report(&format!("SKIPPED {TEST}: pwsh is not installed")),
    };
    let mut parts = version.split(['.', '-']).map(|n| n.parse::<u32>().unwrap_or(0));
    let (major, minor) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    if (major, minor) < (7, 4) {
        return report(&format!(
            "SKIPPED {TEST}: the script needs PowerShell 7.4 or later; found {version}"
        ));
    }
    run_walkthrough(TEST, "pwsh", &PWSH_ARGS);
}

/// Stable builds may register login autostart on first start; only a
/// development build is guaranteed to leave the user's session untouched.
fn walkthrough_unsupported() -> Option<String> {
    let channel = env!("MISTL_CHANNEL");
    (channel != "dev").then(|| format!("needs a dev-channel build; this one is {channel}"))
}

fn run_walkthrough(test: &str, interpreter: &str, args: &[&str]) {
    let mistl = Path::new(env!("CARGO_BIN_EXE_mistl"));
    let scratch = Scratch::new(mistl);
    let tmp = scratch.root.join("tmp");
    let bin = scratch.root.join("bin");
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    let relay = closed_loopback_relay();
    write_shim(&bin, mistl, &relay);

    let epoch = Instant::now();
    let model = MockModel::start(epoch).expect("bind the loopback mock model");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(bin.clone()).chain(std::env::split_paths(&path)),
    )
    .unwrap();
    let mut command = Command::new(interpreter);
    command
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("PATH", path)
        .env("MISTL_FIRST_RUN_BASE_URL", &model.url)
        .env("MISTL_FIRST_RUN_MODEL", MODEL)
        .env_remove("MISTL_FIRST_RUN_API_KEY");
    for name in ["TMPDIR", "TMP", "TEMP"] {
        command.env(name, &tmp);
    }
    if cfg!(all(unix, not(target_os = "macos"))) {
        for name in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"] {
            let dir = scratch.root.join("xdg").join(name.to_ascii_lowercase());
            std::fs::create_dir_all(&dir).unwrap();
            command.env(name, dir);
        }
    }
    let child = command
        .spawn()
        .unwrap_or_else(|error| panic!("start {interpreter}: {error}"));
    let run = Transcript::follow(child, epoch);
    let (status, lines) = run.finish(WALKTHROUGH_LIMIT);
    let requests = model.requests();
    drop(model);

    let transcript = render(&lines);
    let stages = stage_report(&lines, &requests, status.as_ref().map(|(_, at)| *at));
    report(&format!("{test}: stage durations\n{stages}"));
    let demo = lines
        .iter()
        .find_map(|line| line.text.trim().strip_prefix("First-run files: "))
        .map(PathBuf::from);
    let logs = demo.as_deref().map(daemon_logs).unwrap_or_default();
    let context = || {
        format!(
            "{test}\n--- stages ---\n{stages}\n--- transcript ---\n{transcript}\n--- model requests ---\n{}\n--- daemon logs ---\n{logs}",
            serde_json::to_string_pretty(&requests).unwrap(),
        )
    };
    let Some((status, _)) = status else {
        panic!(
            "the walkthrough did not finish within {WALKTHROUGH_LIMIT:?}\n{}",
            context()
        );
    };
    assert!(status.success(), "the script failed: {status}\n{}", context());
    let demo = demo.unwrap_or_else(|| panic!("no first-run directory\n{}", context()));
    assert!(
        demo.starts_with(&tmp),
        "the walkthrough left the scratch directory\n{}",
        context()
    );
    assert!(
        transcript.contains("Summary and all notes were restored and matched the originals"),
        "{}",
        context()
    );

    // Each Agent turn asked for the files, received their content through
    // read_file results and answered with the configured model.
    let chats: Vec<&Value> = requests.iter().filter(|r| r["kind"] == "chat").collect();
    for request in &requests {
        assert!(
            request["kind"] == "chat" || request["kind"] == "models",
            "unexpected request to the model endpoint: {request}\n{}",
            context()
        );
    }
    for chat in &chats {
        assert_eq!(chat["model"], MODEL, "{}", context());
    }
    let answered = |files: &[&str]| {
        chats.iter().any(|chat| {
            chat["reply"] == "answer"
                && files.iter().all(|file| {
                    chat["verified"]
                        .as_array()
                        .is_some_and(|names| names.iter().any(|name| name == file))
                })
        })
    };
    assert!(
        answered(&NOTES),
        "the summary turn did not read all three notes\n{}",
        context()
    );
    assert!(
        answered(&["summary.md", "weekend-plan.md"]),
        "the follow-up turn did not read the restored files\n{}",
        context()
    );

    let summary = read_text(&demo.join("summary.md"));
    assert!(
        summary.contains(SUMMARY_MARKER) && summary.contains(SATURDAY),
        "summary.md: {summary}\n{}",
        context()
    );
    let follow_up = read_text(&demo.join("follow-up.txt"));
    assert!(
        follow_up.contains(SATURDAY),
        "follow-up.txt: {follow_up}\n{}",
        context()
    );

    // All four restored files match their originals byte for byte.
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/first-run");
    for name in NOTES {
        let restored = read_bytes(&demo.join("restored").join(name));
        assert_eq!(restored, read_bytes(&examples.join(name)), "{name}");
        assert_eq!(restored, read_bytes(&demo.join("notes").join(name)), "{name}");
    }
    assert_eq!(
        read_bytes(&demo.join("restored/summary.md")),
        summary.as_bytes(),
        "restored summary.md"
    );
    assert_eq!(
        read_text(&demo.join("cids.tsv")).lines().count(),
        4,
        "four stored documents"
    );

    // The instance lived under the scratch state directory, signaling stayed
    // on the closed loopback seed, and the script stopped its daemon.
    let state = demo.join("state");
    let config = read_text(&state.join("dev/first-run/config/config.toml"));
    assert!(
        config.contains(&relay),
        "the loopback signaling seed was not in effect:\n{config}"
    );
    let stopped = instance_command(mistl, &state)
        .args(["daemon", "status"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        !stopped.status.success(),
        "the first-run daemon is still running\n{}",
        context()
    );
    assert!(
        String::from_utf8_lossy(&stopped.stderr).contains("not running"),
        "daemon status: {}",
        String::from_utf8_lossy(&stopped.stderr)
    );
}

fn instance_command(mistl: &Path, state: &Path) -> Command {
    let mut command = Command::new(mistl);
    command
        .args(["--instance", "first-run", "--state-dir"])
        .arg(state)
        .arg("--no-tray");
    command
}

fn read_bytes(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn read_text(path: &Path) -> String {
    String::from_utf8_lossy(&read_bytes(path)).into_owned()
}

/// A loopback relay URL nobody listens on. Explicit seeds replace the public
/// relay list, so turning the network on reaches no public relay.
fn closed_loopback_relay() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("ws://127.0.0.1:{port}")
}

/// Puts a `mistl` first on PATH that forwards to the built binary. Before
/// forwarding, it adds the signaling seed to the config the script wrote for
/// its instance. The script writes that config before any daemon starts, and
/// every later command passes through the shim first, so the seed is in place
/// before `network on`. Only the scratch instance's config is touched.
fn write_shim(bin: &Path, mistl: &Path, relay: &str) {
    if cfg!(windows) {
        let shim = format!(
            "@echo off\r\n\
             setlocal\r\n\
             if /i not \"%~3\"==\"--state-dir\" goto run\r\n\
             for /d %%C in (\"%~4\\*\") do call :seed \"%%~C\\first-run\\config\\config.toml\"\r\n\
             :run\r\n\
             endlocal & \"{mistl}\" %*\r\n\
             exit /b\r\n\
             :seed\r\n\
             if not exist \"%~1\" exit /b 0\r\n\
             findstr /b /l /c:\"[network]\" \"%~1\" >nul && exit /b 0\r\n\
             >>\"%~1\" echo.\r\n\
             >>\"%~1\" echo [network]\r\n\
             >>\"%~1\" echo signaling_relays = [\"{relay}\"]\r\n\
             exit /b 0\r\n",
            mistl = mistl.display()
        );
        std::fs::write(bin.join("mistl.cmd"), shim).unwrap();
        return;
    }
    let quoted = format!("'{}'", mistl.display().to_string().replace('\'', r"'\''"));
    let shim = format!(
        r#"#!/bin/sh
state=
previous=
for argument in "$@"; do
    [ "$previous" != --state-dir ] || state=$argument
    previous=$argument
done
if [ -n "$state" ]; then
    for config in "$state"/*/first-run/config/config.toml; do
        if [ -f "$config" ] && ! grep -q '^\[network\]' "$config"; then
            printf '\n[network]\nsignaling_relays = ["%s"]\n' '{relay}' >> "$config"
        fi
    done
fi
exec {quoted} "$@"
"#
    );
    let path = bin.join("mistl");
    std::fs::write(&path, shim).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// Scratch directory for one walkthrough. Dropping it stops any first-run
/// daemon left behind (a timeout or a failed step) and removes everything.
struct Scratch {
    root: PathBuf,
    mistl: PathBuf,
}

impl Scratch {
    fn new(mistl: &Path) -> Self {
        let name = format!("mistl-first-run-e2e-{}", uuid::Uuid::new_v4().simple());
        let root = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&root).unwrap();
        Self {
            root,
            mistl: mistl.to_owned(),
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let runs = std::fs::read_dir(self.root.join("tmp"))
            .into_iter()
            .flatten()
            .flatten();
        for run in runs {
            let state = run.path().join("state");
            if !state.is_dir() {
                continue;
            }
            let stop = instance_command(&self.mistl, &state)
                .args(["daemon", "stop"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            if let Ok(child) = stop {
                wait_or_kill(child, Duration::from_secs(30));
            }
        }
        // Windows may hold files briefly after the daemon exits.
        for _ in 0..20 {
            if std::fs::remove_dir_all(&self.root).is_ok() || !self.root.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        report(&format!("could not remove {}", self.root.display()));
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

struct Line {
    at: Duration,
    stream: &'static str,
    text: String,
}

/// Script output with the time each line arrived.
struct Transcript {
    child: Child,
    lines: Arc<Mutex<Vec<Line>>>,
    readers: Vec<JoinHandle<()>>,
    epoch: Instant,
}

impl Transcript {
    fn follow(mut child: Child, epoch: Instant) -> Self {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let stdout: Box<dyn Read + Send> = Box::new(child.stdout.take().unwrap());
        let stderr: Box<dyn Read + Send> = Box::new(child.stderr.take().unwrap());
        let readers = [("out", stdout), ("err", stderr)]
            .into_iter()
            .map(|(stream, pipe)| {
                let lines = lines.clone();
                std::thread::spawn(move || {
                    let mut pipe = BufReader::new(pipe);
                    let mut buffer = Vec::new();
                    while matches!(pipe.read_until(b'\n', &mut buffer), Ok(n) if n > 0) {
                        let text = String::from_utf8_lossy(&buffer).trim_end().to_owned();
                        let at = epoch.elapsed();
                        lines.lock().unwrap().push(Line { at, stream, text });
                        buffer.clear();
                    }
                })
            })
            .collect();
        Self {
            child,
            lines,
            readers,
            epoch,
        }
    }

    /// The exit status and when it came, or `None` after a timeout (the
    /// script is killed), plus every line read so far.
    fn finish(self, limit: Duration) -> (Option<(ExitStatus, Duration)>, Vec<Line>) {
        let status = wait_or_kill(self.child, limit).map(|status| (status, self.epoch.elapsed()));
        // A leftover daemon could keep a pipe open; do not wait on it forever.
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.readers.iter().any(|r| !r.is_finished()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let lines = std::mem::take(&mut *self.lines.lock().unwrap());
        (status, lines)
    }
}

fn render(lines: &[Line]) -> String {
    lines
        .iter()
        .map(|line| {
            format!(
                "[{:>7.2}s {}] {}\n",
                line.at.as_secs_f64(),
                line.stream,
                line.text
            )
        })
        .collect()
}

/// Durations of the guide's stages, taken from script output and the mock's
/// request log. These are machine times, not how long a person needs.
fn stage_report(lines: &[Line], requests: &[Value], exited: Option<Duration>) -> String {
    let after = |start: Duration, matches: &dyn Fn(&str) -> bool| {
        lines
            .iter()
            .find(|line| line.at >= start && matches(line.text.trim()))
            .map(|line| line.at)
    };
    let first_chat = requests
        .iter()
        .find(|r| r["kind"] == "chat")
        .and_then(|r| r["at_ms"].as_u64())
        .map(Duration::from_millis);
    let mut ends = Vec::new();
    let mut start = Duration::ZERO;
    let mut push = |label: &str, end: Option<Duration>, start: &mut Duration| {
        ends.push((label.to_owned(), end.map(|end| end.saturating_sub(*start))));
        if let Some(end) = end {
            *start = end;
        }
    };
    let notes = after(start, &|text| text.ends_with("  weekend-plan.md"));
    push("1. start the instance and store the notes", notes, &mut start);
    let connect = first_chat.filter(|at| *at >= start);
    push("2. connect the model (until the first model request)", connect, &mut start);
    let summary = after(start, &|text| text.ends_with("  summary.md"));
    push("3. Agent summary and store it", summary, &mut start);
    let restored = lines
        .iter()
        .filter(|line| line.at >= start && line.text.trim().starts_with("saved "))
        .nth(3)
        .map(|line| line.at);
    push("4. restart and restore all four", restored, &mut start);
    let follow_up = after(start, &|text| text.contains("Summary and all notes were restored"));
    push("5. ask again after the restart", follow_up, &mut start);
    push("6. stop the daemon", exited.filter(|at| *at >= start), &mut start);
    let mut text: String = ends
        .iter()
        .map(|(label, duration)| match duration {
            Some(duration) => format!("  {label}: {:.1}s\n", duration.as_secs_f64()),
            None => format!("  {label}: not reached\n"),
        })
        .collect();
    if let Some(exited) = exited {
        text.push_str(&format!("  total: {:.1}s\n", exited.as_secs_f64()));
    }
    text
}

/// Tails of the daemon logs under a first-run directory, for failures.
fn daemon_logs(demo: &Path) -> String {
    let mut out = String::new();
    let mut pending = vec![demo.join("state")];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "log") {
                let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap_or_default())
                    .into_owned();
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
/// prompt, and answers only after the tool results contain those files.
struct MockModel {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MockModel {
    fn start(epoch: Instant) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let url = format!("http://{}/v1", listener.local_addr()?);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (requests, stop) = (requests.clone(), stop.clone());
            std::thread::spawn(move || accept_loop(listener, requests, stop, epoch))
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

fn accept_loop(
    listener: TcpListener,
    requests: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    epoch: Instant,
) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                let requests = requests.clone();
                std::thread::spawn(move || {
                    if let Err(error) = respond(stream, &requests, epoch) {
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

fn respond(
    stream: TcpStream,
    requests: &Mutex<Vec<Value>>,
    epoch: Instant,
) -> std::io::Result<()> {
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
    let (status, mut record, reply) = route(&method, &path, &body);
    record["at_ms"] = json!(epoch.elapsed().as_millis() as u64);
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
            "data": [{"id": MODEL, "object": "model", "owned_by": "first-run-test"}],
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
            "id": "chatcmpl-first-run",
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
        if !offers_read_file || requested.is_empty() {
            record["reply"] = json!("refused");
            let text = "The mock model expected the read_file tool and Markdown file names.";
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
            let (name, evidence) = EVIDENCE.iter().find(|(file, _)| *file == name)?;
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
    } else if requested.iter().any(|name| name == "summary.md") {
        record["reply"] = json!("answer");
        format!("The first Saturday task is to use the {SATURDAY}.")
    } else {
        record["reply"] = json!("answer");
        format!(
            "- {SUMMARY_MARKER}: a desk garden, a reading corner and a weekend plan.\n\
             - Saturday: use the {SATURDAY}.\n\
             - Then move the heavy books to the bottom row and check the shelf."
        )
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

#[test]
fn mock_model_reads_files_before_answering() {
    let prompt = "Use read_file to read desk-garden.md, reading-corner.md and weekend-plan.md.";
    assert_eq!(markdown_names(prompt), NOTES);
    let tools = json!([{"type": "function", "function": {"name": "read_file"}}]);
    let first = json!({
        "model": MODEL,
        "tools": tools,
        "messages": [{"role": "system", "content": "x"}, {"role": "user", "content": prompt}],
    });
    let (message, record) = chat_reply(&first);
    assert_eq!(record["reply"], "tool_calls");
    let calls = message["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 3);
    let notes = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/first-run");
    let mut messages = first["messages"].as_array().unwrap().clone();
    messages.push(message.clone());
    for call in calls {
        let path: Value =
            serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
        let text = read_text(&notes.join(path["path"].as_str().unwrap()));
        messages.push(json!({"role": "tool", "tool_call_id": call["id"], "content": text}));
    }
    let second = json!({"model": MODEL, "tools": tools, "messages": messages});
    let (message, record) = chat_reply(&second);
    assert_eq!(record["reply"], "answer", "{record}");
    let summary = message["content"].as_str().unwrap();
    assert!(summary.contains(SATURDAY) && summary.contains(SUMMARY_MARKER));

    // Tool results without the file content do not produce an answer.
    let mut empty = second.clone();
    for message in empty["messages"].as_array_mut().unwrap() {
        if message["role"] == "tool" {
            message["content"] = json!("error: not found");
        }
    }
    assert_eq!(chat_reply(&empty).1["reply"], "missing");
}
