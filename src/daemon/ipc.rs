//! Local IPC between the CLI and the daemon: newline-delimited JSON over a
//! loopback TCP socket. The daemon writes `daemon.json` (port + random token)
//! into the data dir; clients read it to connect and authenticate.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::config;
use crate::daemon::AppState;

#[derive(Serialize, Deserialize)]
struct DaemonInfo {
    pid: u32,
    port: u16,
    token: String,
    #[serde(default)]
    channel: String,
    #[serde(default)]
    instance: String,
    #[serde(default)]
    build_id: String,
    #[serde(default)]
    ipc_version: u32,
    #[serde(default)]
    run_id: String,
}

#[derive(Serialize, Deserialize)]
struct Request {
    token: String,
    cmd: String,
    #[serde(default)]
    args: Value,
    channel: String,
    instance: String,
    ipc_version: u32,
}

#[derive(Serialize, Deserialize)]
struct Response {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn info_path() -> Result<PathBuf> {
    Ok(config::data_dir()?.join("daemon.json"))
}

pub struct IpcServer {
    run_id: String,
    port: u16,
    handle: JoinHandle<()>,
}

impl IpcServer {
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Stop accepting connections and remove the discovery file.
    pub async fn close(self) {
        self.handle.abort();
        if let Ok(path) = info_path()
            && crate::runtime::same_file_owner(&path, &self.run_id)
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Bind the IPC listener, publish `daemon.json`, and serve requests until
/// aborted via [`IpcServer::close`].
pub async fn serve(state: Arc<AppState>) -> Result<IpcServer> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();

    let mut token_bytes = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut token_bytes);
    let token: String = token_bytes.iter().map(|b| format!("{b:02x}")).collect();

    let info = DaemonInfo {
        channel: crate::runtime::CHANNEL.into(),
        instance: crate::runtime::context().instance.clone(),
        build_id: crate::runtime::BUILD_ID.into(),
        ipc_version: crate::runtime::IPC_VERSION,
        run_id: format!("{:016x}", rand::random::<u64>()),
        pid: std::process::id(),
        port,
        token: token.clone(),
    };
    crate::statefile::write_private(&info_path()?, &serde_json::to_vec(&info)?)?;

    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    let handle = tokio::spawn(async move {
        loop {
            let (socket, addr) = match listener.accept().await {
                Ok(pair) => pair,
                Err(error) => {
                    warn!(%error, "ipc accept failed");
                    continue;
                }
            };
            // Cap concurrent connections; excess ones are dropped at once.
            let Ok(permit) = slots.clone().try_acquire_owned() else {
                debug!(%addr, "ipc connection refused: too many open connections");
                continue;
            };
            debug!(%addr, "ipc connection");
            let state = state.clone();
            let token = token.clone();
            tokio::spawn(async move {
                if let Err(error) = handle_connection(socket, state, token, permit).await {
                    debug!(%error, "ipc connection ended with error");
                }
            });
        }
    });

    Ok(IpcServer {
        port,
        handle,
        run_id: info.run_id,
    })
}

/// Longest request line accepted from a client; longer lines drop the
/// connection instead of buffering without bound (the peer may be
/// unauthenticated).
const MAX_LINE_BYTES: usize = 1024 * 1024;
/// Concurrent IPC connections served at once.
const MAX_CONNECTIONS: usize = 32;
/// How long an authenticated connection may sit idle between requests. The
/// CLI sends one request per connection and waits for its reply, so this only
/// reaps abandoned sockets (a slow command is not "idle": the timeout covers
/// reading the next request, not running the current one).
const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// How long a fresh connection has to deliver its first (authenticating) line.
const FIRST_LINE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Constant-time equality for the shared token.
fn token_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= usize::from(a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0));
    }
    diff == 0
}

/// Reads one `\n`-terminated line of at most `max` bytes. `Ok(None)` means
/// clean EOF; a line that exceeds `max` is an error.
pub(crate) async fn read_line_limited<R>(reader: &mut R, max: usize) -> Result<Option<String>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    let mut buf = Vec::new();
    let read = (&mut *reader)
        .take(max as u64 + 1)
        .read_until(b'\n', &mut buf)
        .await?;
    if read == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
    } else if buf.len() > max {
        bail!("ipc request line exceeds {max} bytes");
    }
    Ok(Some(
        String::from_utf8(buf).context("ipc request is not UTF-8")?,
    ))
}

async fn handle_connection(
    socket: tokio::net::TcpStream,
    state: Arc<AppState>,
    token: String,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<()> {
    let (read_half, mut write_half) = socket.into_split();
    let mut reader = TokioBufReader::new(read_half);
    let mut first = true;

    loop {
        let line = if first {
            first = false;
            tokio::time::timeout(
                FIRST_LINE_TIMEOUT,
                read_line_limited(&mut reader, MAX_LINE_BYTES),
            )
            .await
            .context("ipc client sent no request in time")??
        } else {
            tokio::time::timeout(IDLE_TIMEOUT, read_line_limited(&mut reader, MAX_LINE_BYTES))
                .await
                .context("ipc connection idle")??
        };
        let Some(line) = line else { break };
        // Anything but a valid, authenticated request ends the connection
        // after the error reply (no retrying tokens on one socket).
        let mut close_after = true;
        let response = match serde_json::from_str::<Request>(&line) {
            Ok(request)
                if token_eq(&request.token, &token)
                    && request.channel == crate::runtime::CHANNEL
                    && request.instance == crate::runtime::context().instance
                    && request.ipc_version == crate::runtime::IPC_VERSION =>
            {
                if request.cmd == "mcp.attach" {
                    // The stream becomes an MCP-only connection, with a
                    // separate quota from normal daemon command requests.
                    let agent = state.mcp.agent_permit();
                    let response = Response {
                        ok: agent.is_some(),
                        data: None,
                        error: agent
                            .is_none()
                            .then(|| "MCP agent connection limit reached".into()),
                    };
                    let mut bytes = serde_json::to_vec(&response)?;
                    bytes.push(b'\n');
                    write_half.write_all(&bytes).await?;
                    let Some(agent) = agent else {
                        return Ok(());
                    };
                    drop(permit);
                    return state.mcp.serve(reader, write_half, agent).await;
                }
                close_after = false;
                let dispatch = crate::daemon::dispatch_as(
                    crate::daemon::Caller::Ipc,
                    &request.cmd,
                    request.args,
                    &state,
                );
                let result = if matches!(request.cmd.as_str(), "agentnet.call" | "agentnet.poll") {
                    // Dropping a waiting client lets the call drop its
                    // pending offer and send a signed cancellation.
                    tokio::pin!(dispatch);
                    tokio::select! {
                        next = reader.fill_buf() => {
                            if next?.is_empty() {
                                return Ok(());
                            }
                            // Preserve a pipelined request for the next iteration.
                            dispatch.await
                        }
                        result = &mut dispatch => result,
                    }
                } else {
                    dispatch.await
                };
                match result {
                    Ok(data) => Response {
                        ok: true,
                        data: Some(data),
                        error: None,
                    },
                    Err(error) => Response {
                        ok: false,
                        data: None,
                        error: Some(format!("{error:#}")),
                    },
                }
            }
            Ok(_) => Response {
                ok: false,
                data: None,
                error: Some("invalid token".into()),
            },
            Err(error) => Response {
                ok: false,
                data: None,
                error: Some(format!("bad request: {error}")),
            },
        };
        let mut payload = serde_json::to_vec(&response)?;
        payload.push(b'\n');
        write_half.write_all(&payload).await?;
        if close_after {
            break;
        }
    }
    Ok(())
}

/// Send one request to the running daemon (synchronous; used from the CLI
/// process which has no tokio runtime).
pub fn client_request(cmd: &str, args: Value) -> Result<Value> {
    client_request_at(&info_path()?, cmd, args)
}

/// One cancellable AgentNet request on the same authenticated IPC transport.
pub(crate) async fn agentnet_request(cmd: &str, args: Value) -> Result<Value> {
    use std::time::Duration;

    let path = info_path()?;
    let info = checked_discovery(&path)?;
    let socket = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect(("127.0.0.1", info.port)),
    )
    .await
    .context("daemon connection timed out")?
    .map_err(|_| unreachable(&path, Some(&info.run_id)))?;
    let (read, mut write) = socket.into_split();
    let mut reader = TokioBufReader::new(read);
    tokio::time::timeout(Duration::from_secs(read_timeout_secs(cmd)), async {
        let mut bytes = serde_json::to_vec(&authenticated_request(info, cmd, args))?;
        bytes.push(b'\n');
        write.write_all(&bytes).await?;
        let line = read_line_limited(&mut reader, MAX_LINE_BYTES)
            .await?
            .context("daemon closed the IPC connection")?;
        response_data(serde_json::from_str(&line).context("invalid IPC response")?)
    })
    .await
    .context("agentnet IPC request timed out")?
}

/// Open an authenticated MCP session for the built-in async agent. Do not
/// start a daemon or send its credentials to a different instance/build.
pub(crate) async fn mcp_attach() -> Result<(
    TokioBufReader<tokio::net::tcp::OwnedReadHalf>,
    tokio::net::tcp::OwnedWriteHalf,
)> {
    mcp_attach_at(&info_path()?).await
}

async fn mcp_attach_at(
    path: &Path,
) -> Result<(
    TokioBufReader<tokio::net::tcp::OwnedReadHalf>,
    tokio::net::tcp::OwnedWriteHalf,
)> {
    let info = checked_discovery(path)?;
    let socket = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::net::TcpStream::connect(("127.0.0.1", info.port)),
    )
    .await
    .context("MCP connection timed out")?
    .map_err(|_| unreachable(path, Some(&info.run_id)))?;
    let (read, mut write) = socket.into_split();
    let mut reader = TokioBufReader::new(read);
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let mut bytes = serde_json::to_vec(&mcp_attach_request(info))?;
        bytes.push(b'\n');
        write.write_all(&bytes).await?;
        let line = read_line_limited(&mut reader, 4096)
            .await?
            .context("daemon closed MCP attach connection")?;
        let response: Response =
            serde_json::from_str(&line).context("invalid MCP attach response")?;
        check_mcp_attach(response)
    })
    .await
    .context("MCP attach timed out")??;
    Ok((reader, write))
}

const BETWEEN: &str = "daemon is starting or stopping";

/// Whether a request failed because a daemon process exists but does not answer
/// (yet, or any more), as opposed to "daemon is not running".
pub(crate) fn is_between(error: &anyhow::Error) -> bool {
    error.to_string().contains(BETWEEN)
}

/// Why no daemon answers for the discovery file at `path`; `run_id` is the run
/// whose port refused the connection. The daemon holds its lock from before it
/// writes the file until it exits, so the lock tells a missing daemon from one
/// that starts or stops.
fn unreachable(path: &Path, run_id: Option<&str>) -> anyhow::Error {
    let held = crate::runtime::hold_daemon_start(&path.with_file_name("daemon.lock"));
    if matches!(held, Ok(None)) {
        return anyhow::anyhow!(
            "{BETWEEN} and does not answer; try again in a moment (if this stays, see daemon.log)"
        );
    }
    // Left behind by a daemon that crashed or was killed. Only while the lock is
    // held: a daemon starting now could replace the file between the check and
    // the removal, and nobody would find it for as long as it runs.
    if let (Ok(Some(_)), Some(run_id)) = (&held, run_id)
        && crate::runtime::same_file_owner(path, run_id)
    {
        let _ = std::fs::remove_file(path);
    }
    anyhow::anyhow!("daemon is not running (start it with `mistl daemon start`)")
}

/// Reads the discovery file. Without a daemon holding the lock the file is a
/// leftover, and its port may belong to another program by now: do not connect.
fn read_discovery(path: &Path) -> Result<DaemonInfo> {
    let bytes = std::fs::read(path).map_err(|_| unreachable(path, None))?;
    let info: DaemonInfo = serde_json::from_slice(&bytes).context("parsing daemon.json")?;
    // Daemons from before the lock wrote no run_id.
    let held = crate::runtime::hold_daemon_start(&path.with_file_name("daemon.lock"));
    if !info.run_id.is_empty() && matches!(held, Ok(Some(_))) {
        return Err(unreachable(path, Some(&info.run_id)));
    }
    Ok(info)
}

/// Discovery checks for clients that require a running, compatible daemon.
fn checked_discovery(path: &Path) -> Result<DaemonInfo> {
    let info = read_discovery(path)?;
    if info.channel != crate::runtime::CHANNEL
        || info.instance != crate::runtime::context().instance
        || info.ipc_version != crate::runtime::IPC_VERSION
    {
        bail!("daemon identity/protocol mismatch");
    }
    if crate::runtime::CHANNEL == "dev" && info.build_id != crate::runtime::BUILD_ID {
        bail!(
            "development daemon build differs from this CLI; restart that instance with the rebuilt binary"
        );
    }
    Ok(info)
}

fn mcp_attach_request(info: DaemonInfo) -> Request {
    authenticated_request(info, "mcp.attach", Value::Null)
}

fn authenticated_request(info: DaemonInfo, cmd: &str, args: Value) -> Request {
    Request {
        token: info.token,
        cmd: cmd.into(),
        args,
        channel: crate::runtime::CHANNEL.into(),
        instance: crate::runtime::context().instance.clone(),
        ipc_version: crate::runtime::IPC_VERSION,
    }
}

fn check_mcp_attach(response: Response) -> Result<()> {
    if !response.ok {
        bail!(
            "MCP attach rejected: {}",
            response.error.unwrap_or_default()
        );
    }
    Ok(())
}

/// Attach to the existing daemon, without starting it. After the ordinary
/// authenticated IPC handshake, relay only MCP JSON-RPC on stdio.
pub fn mcp_stdio() -> Result<()> {
    let path = info_path()?;
    let info = checked_discovery(&path)?;
    let mut socket = TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], info.port)),
        std::time::Duration::from_secs(5),
    )
    .map_err(|_| unreachable(&path, Some(&info.run_id)))?;
    socket.set_read_timeout(Some(std::time::Duration::from_secs(15)))?;
    socket.set_write_timeout(Some(std::time::Duration::from_secs(15)))?;
    let request = mcp_attach_request(info);
    let mut bytes = serde_json::to_vec(&request)?;
    bytes.push(b'\n');
    socket.write_all(&bytes)?;
    let mut reader = BufReader::new(socket.try_clone()?);
    let mut line = String::new();
    reader.by_ref().take(4096).read_line(&mut line)?;
    let response: Response = serde_json::from_str(&line).context("invalid MCP attach response")?;
    check_mcp_attach(response)?;
    socket.set_read_timeout(None)?;
    relay_stdio(socket, reader, std::io::stdin(), std::io::stdout().lock())
}

fn relay_stdio<R: Read + Send + 'static, W: Write>(
    mut socket: TcpStream,
    mut reader: BufReader<TcpStream>,
    mut input: R,
    mut output: W,
) -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let eof = Arc::new(AtomicBool::new(false));
    let input_eof = eof.clone();
    // A blocking stdin read must not keep the process alive after the
    // daemon closes the socket. Process exit releases the detached thread.
    std::thread::spawn(move || {
        let result = std::io::copy(&mut input, &mut socket);
        input_eof.store(result.is_ok(), Ordering::Release);
        let _ = socket.shutdown(std::net::Shutdown::Write);
    });
    let mut buf = [0; 8192];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        output.write_all(&buf[..n])?;
        output.flush()?;
    }
    if !eof.load(Ordering::Acquire) {
        bail!("MCP daemon connection closed");
    }
    Ok(())
}

fn client_request_at(path: &Path, cmd: &str, args: Value) -> Result<Value> {
    let info = read_discovery(path)?;

    // Check liveness before compatibility: a stale legacy discovery file must
    // not block startup. Never send credentials to an incompatible listener.
    let stream = match TcpStream::connect(("127.0.0.1", info.port)) {
        Ok(stream) => stream,
        Err(_) => return Err(unreachable(path, Some(&info.run_id))),
    };

    if info.channel != crate::runtime::CHANNEL
        || info.instance != crate::runtime::context().instance
        || info.ipc_version != crate::runtime::IPC_VERSION
    {
        bail!("daemon identity/protocol mismatch (legacy daemon must be stopped before migration)");
    }
    if crate::runtime::CHANNEL == "dev"
        && info.build_id != crate::runtime::BUILD_ID
        && !matches!(
            cmd,
            "daemon.status" | "daemon.stop" | "daemon.restart" | "network.status"
        )
    {
        bail!(
            "development daemon build differs from this CLI; stop that instance and start the rebuilt binary"
        );
    }

    stream.set_read_timeout(Some(std::time::Duration::from_secs(read_timeout_secs(cmd))))?;
    stream.set_write_timeout(Some(std::time::Duration::from_secs(30)))?;

    let request = authenticated_request(info, cmd, args);
    let mut writer = stream.try_clone()?;
    let mut payload = serde_json::to_vec(&request)?;
    payload.push(b'\n');
    writer.write_all(&payload)?;
    writer.flush()?;

    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let response: Response = serde_json::from_str(line.trim())
        .with_context(|| format!("bad response from daemon: {line}"))?;
    response_data(response)
}

fn read_timeout_secs(cmd: &str) -> u64 {
    // `vm.create` may download a base image first; `vm.stop` waits for an
    // ACPI shutdown before falling back to a hard stop.
    match cmd {
        "vm.create" | "vm.checkpoint" | "vm.restore" | "vm.move" => 1800,
        "vm.ha.disable" | "vm.protect" => 90,
        "vm.start" | "vm.stop" | "vm.rm" | "vm.connect" => 180,
        "diag.ai" => crate::diag::AI_TIMEOUT_SECS + 15,
        "agentnet.call" => crate::agentnet::MAX_TIMEOUT_SECS + 15,
        "agentnet.poll" => crate::agentnet::MAX_WAIT_SECS + 15,
        // Up to three answers from other daemons.
        "board.task.claim" | "board.task.release" | "board.task.done" => 90,
        // The first semantic search embeds every post.
        "board.search" => 600,
        _ => 30,
    }
}

fn response_data(response: Response) -> Result<Value> {
    if response.ok {
        Ok(response.data.unwrap_or(Value::Null))
    } else {
        bail!(
            "{}",
            response
                .error
                .unwrap_or_else(|| "unknown daemon error".into())
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct LegacyDiscovery(PathBuf);

    impl LegacyDiscovery {
        fn new(port: u16) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mistl-legacy-discovery-{:016x}.json",
                rand::random::<u64>()
            ));
            crate::statefile::write_private(
                &path,
                &serde_json::to_vec(&serde_json::json!({
                    "pid": std::process::id(), "port": port, "token": "test-token"
                }))
                .unwrap(),
            )
            .unwrap();
            Self(path)
        }
    }

    impl Drop for LegacyDiscovery {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[tokio::test]
    async fn agent_mcp_attach_authenticates_and_preserves_buffered_frames() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let discovery = LegacyDiscovery::new(port);
        let info = DaemonInfo {
            pid: std::process::id(),
            port,
            token: "test-token".into(),
            channel: crate::runtime::CHANNEL.into(),
            instance: crate::runtime::context().instance.clone(),
            build_id: crate::runtime::BUILD_ID.into(),
            ipc_version: crate::runtime::IPC_VERSION,
            run_id: "test-run".into(),
        };
        crate::statefile::write_private(&discovery.0, &serde_json::to_vec(&info).unwrap()).unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (read, mut write) = socket.into_split();
            let mut reader = TokioBufReader::new(read);
            let line = read_line_limited(&mut reader, 4096).await.unwrap().unwrap();
            let req: Request = serde_json::from_str(&line).unwrap();
            assert_eq!(req.cmd, "mcp.attach");
            assert_eq!(req.token, "test-token");
            assert_eq!(req.channel, info.channel);
            assert_eq!(req.instance, info.instance);
            assert_eq!(req.ipc_version, info.ipc_version);
            write.write_all(b"{\"ok\":true}\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n").await.unwrap();
        });
        let (mut reader, _writer) = mcp_attach_at(&discovery.0).await.unwrap();
        let line = read_line_limited(&mut reader, 4096).await.unwrap().unwrap();
        let message: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(message["method"], "notifications/tools/list_changed");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn agent_mcp_attach_missing_discovery_is_an_error() {
        let discovery = LegacyDiscovery::new(0);
        let path = discovery.0.clone();
        drop(discovery);
        let error = mcp_attach_at(&path).await.err().unwrap();
        assert!(error.to_string().contains("daemon is not running"));
        assert!(!path.exists());
    }

    #[test]
    fn stale_legacy_discovery_does_not_block_startup() {
        // Held without listening, so the port refuses connections and stays ours.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let discovery = LegacyDiscovery::new(socket.local_addr().unwrap().port());

        let error = client_request_at(&discovery.0, "daemon.status", Value::Null).unwrap_err();
        assert!(error.to_string().contains("daemon is not running"));
        // Legacy entries have no run_id, so they are left for startup to replace.
        assert!(discovery.0.exists());
    }

    #[tokio::test]
    async fn a_starting_daemon_is_told_apart_and_keeps_its_discovery_file() {
        let dir = std::env::temp_dir().join(format!("mistl-ready-{:016x}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("daemon.json");
        // Held without listening, so the port refuses connections and stays ours.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let info = json!({
            "pid": 1, "port": socket.local_addr().unwrap().port(), "token": "t", "run_id": "run",
        });
        std::fs::write(&path, info.to_string()).unwrap();
        let ask = || client_request_at(&path, "daemon.status", Value::Null).unwrap_err();

        let lock = std::fs::File::create(dir.join("daemon.lock")).unwrap();
        lock.try_lock().unwrap();
        let error = ask();
        assert!(is_between(&error) && !error.to_string().contains("not running"));
        assert!(path.exists());

        lock.unlock().unwrap();
        // Another client asking at the same moment is not a daemon.
        let other = crate::runtime::hold_daemon_start(&dir.join("daemon.lock")).unwrap();
        assert!(other.is_some());
        assert!(ask().to_string().contains("daemon is not running"));
        assert!(!path.exists());
        drop(other);

        // Another program has the port of a daemon that is gone.
        let stranger = socket.listen(1).unwrap().into_std().unwrap();
        std::fs::write(&path, info.to_string()).unwrap();
        assert!(ask().to_string().contains("daemon is not running"));
        let untouched = stranger.accept().unwrap_err();
        assert_eq!(untouched.kind(), std::io::ErrorKind::WouldBlock);
        assert!(!path.exists());

        lock.try_lock().unwrap();
        assert!(is_between(&ask()));
        assert!(is_between(&checked_discovery(&path).err().unwrap()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn live_legacy_discovery_is_rejected_without_sending_credentials() {
        use std::io::Read;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let discovery = LegacyDiscovery::new(listener.local_addr().unwrap().port());

        let error = client_request_at(&discovery.0, "daemon.stop", Value::Null).unwrap_err();
        assert!(error.to_string().contains("identity/protocol mismatch"));
        assert!(discovery.0.exists());
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(1)))
            .unwrap();
        assert_eq!(socket.read(&mut [0; 1]).unwrap(), 0);
    }

    #[test]
    fn token_eq_matches_only_identical_tokens() {
        assert!(token_eq("abc", "abc"));
        assert!(!token_eq("abc", "abd"));
        assert!(!token_eq("abc", "abcd"));
        assert!(!token_eq("", "a"));
        assert!(token_eq("", ""));
    }

    #[tokio::test]
    async fn read_line_limited_splits_lines_and_caps_length() {
        let data = b"hello\nworld\n".to_vec();
        let mut reader = TokioBufReader::new(&data[..]);
        assert_eq!(
            read_line_limited(&mut reader, 16).await.unwrap().as_deref(),
            Some("hello")
        );
        assert_eq!(
            read_line_limited(&mut reader, 16).await.unwrap().as_deref(),
            Some("world")
        );
        assert!(read_line_limited(&mut reader, 16).await.unwrap().is_none());

        let long = [b'a'; 100];
        let mut reader = TokioBufReader::new(&long[..]);
        assert!(read_line_limited(&mut reader, 16).await.is_err());

        // Exactly `max` bytes plus the newline is still accepted.
        let exact = b"0123456789abcdef\n".to_vec();
        let mut reader = TokioBufReader::new(&exact[..]);
        assert_eq!(
            read_line_limited(&mut reader, 16)
                .await
                .unwrap()
                .unwrap()
                .len(),
            16
        );
    }
}
