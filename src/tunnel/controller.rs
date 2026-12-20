//! Forward controller: owns the set of active local port forwards (both
//! `serve` and `connect` direction, TCP and UDP) and the background task
//! driving each one. Ported near-verbatim from the standalone `p2p` crate's
//! `src/controller.rs`; the only seam that changed is the import paths
//! (`crate::X` -> `crate::tunnel::X`, see the integration contract) and the
//! `rtc_manager` type, which is now `crate::tunnel::rtc::RTCManagerHandle`
//! (a room-scoped handle backed by `crate::net`, not a standalone WebRTC
//! mesh owning its own room).
//!
//! [`ForwardStatus`] gets a hand-written [`ForwardStatus::to_json`] rather
//! than a `Serialize` derive: its `spec.direction`/`spec.proto` fields are
//! plain enums (`Direction`, `Proto`) used throughout `src/tunnel/tcp.rs` and
//! `src/tunnel/udp.rs` for pattern matching, and `ForwardState::Error(String)`
//! needs custom shaping into a flat `state`/`error` pair rather than serde's
//! default externally-tagged encoding -- adding derives there would ripple
//! into files this worker doesn't own. See the doc comment on
//! [`ForwardStatus::to_json`] for the exact JSON shape.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tracing::error;

use crate::tunnel::auth::{SharedAuthorizer, allow_all};
use crate::tunnel::forward_runtime::{ForwardRuntime, PeerMetrics};
use crate::tunnel::rtc::RTCManager;
use crate::tunnel::{tcp, udp};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Serve,
    Connect,
}

impl Direction {
    /// `"serve"` / `"connect"` -- matches [`crate::tunnel::forward_store::PersistedForward::direction`]
    /// and the `tunnel.status` wire shape.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Serve => "serve",
            Self::Connect => "connect",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    Tcp,
    Udp,
}

impl Proto {
    pub fn from_name(name: &str) -> Result<Self> {
        match name {
            "tcp" => Ok(Self::Tcp),
            "udp" => Ok(Self::Udp),
            _ => Err(anyhow!("unsupported protocol: {}", name)),
        }
    }

    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardSpec {
    pub direction: Direction,
    pub proto: Proto,
    pub addr: String,
    pub listen_port: i32,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardState {
    Listening,
    Error(String),
    #[allow(dead_code)]
    Stopped,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardStatus {
    pub key: String,
    pub spec: ForwardSpec,
    pub active_conns: usize,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub state: ForwardState,
    pub peers: Vec<PeerMetrics>,
}

impl ForwardStatus {
    /// Renders this status as the `tunnel.status` wire shape used by the
    /// dashboard (`src/web/assets/index.html`) and the TUI. Chosen as a
    /// hand-written method rather than a `Serialize` derive -- see the
    /// module doc comment for why.
    ///
    /// Shape:
    /// ```json
    /// {
    ///   "key": "tcp:80",
    ///   "direction": "serve" | "connect",
    ///   "proto": "tcp" | "udp",
    ///   "addr": "127.0.0.1:80",
    ///   "listen_port": -1,
    ///   "target": "tcp:80",
    ///   "active_conns": 0,
    ///   "bytes_in": 0,
    ///   "bytes_out": 0,
    ///   "state": "listening" | "stopped" | "error",
    ///   "error": null | "message",
    ///   "peers": [{"peer_id": "..", "active_conns": 0, "bytes_in": 0, "bytes_out": 0}]
    /// }
    /// ```
    pub fn to_json(&self) -> Value {
        let (state, error) = match &self.state {
            ForwardState::Listening => ("listening", None),
            ForwardState::Stopped => ("stopped", None),
            ForwardState::Error(msg) => ("error", Some(msg.clone())),
        };
        json!({
            "key": self.key,
            "direction": self.spec.direction.as_str(),
            "proto": self.spec.proto.as_str(),
            "addr": self.spec.addr,
            "listen_port": self.spec.listen_port,
            "target": self.spec.target,
            "active_conns": self.active_conns,
            "bytes_in": self.bytes_in,
            "bytes_out": self.bytes_out,
            "state": state,
            "error": error,
            "peers": self.peers.iter().map(PeerMetrics::to_json).collect::<Vec<_>>(),
        })
    }
}

#[allow(dead_code)]
struct ForwardHandle {
    spec: ForwardSpec,
    runtime: ForwardRuntime,
    state: ForwardState,
    task: Option<JoinHandle<()>>,
}

#[derive(Clone)]
pub struct ForwardController {
    rtc_manager: Option<RTCManager>,
    authorizer: SharedAuthorizer,
    forwards: Arc<RwLock<HashMap<String, ForwardHandle>>>,
}

impl ForwardController {
    // Ported convenience constructor; current call sites all go through
    // `with_authorizer` (or `new_inert` in tests) directly, so this is
    // presently unreachable but kept for upstream-signature parity.
    #[allow(dead_code)]
    pub fn new(rtc_manager: RTCManager) -> Self {
        Self::with_authorizer(rtc_manager, allow_all())
    }

    pub fn with_authorizer(rtc_manager: RTCManager, authorizer: SharedAuthorizer) -> Self {
        Self {
            rtc_manager: Some(rtc_manager),
            authorizer,
            forwards: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_inert() -> Self {
        Self {
            rtc_manager: None,
            authorizer: allow_all(),
            forwards: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn add_forward(&self, spec: ForwardSpec) -> Result<String> {
        self.install(spec, false).await
    }

    /// A saved listener whose port is busy stays visible as an error row.
    pub async fn restore_forward(&self, spec: ForwardSpec) -> Result<String> {
        self.install(spec, true).await
    }

    async fn install(&self, spec: ForwardSpec, restoring: bool) -> Result<String> {
        let key = spec.target.clone();
        anyhow::ensure!(!key.is_empty(), "forward target must not be empty");
        let mut forwards = self.forwards.write().await;
        anyhow::ensure!(
            !forwards.contains_key(&key),
            "forward already exists: {}",
            key
        );
        let runtime = ForwardRuntime::new();
        // Bind before reporting success. Other rooms have independent
        // controllers but share the machine's listener namespace.
        let (task, state) = match self
            .spawn_forward(spec.clone(), key.clone(), runtime.clone())
            .await
        {
            Ok(task) => (task, ForwardState::Listening),
            Err(e) if restoring => (None, ForwardState::Error(e.to_string())),
            Err(e) => return Err(e),
        };
        forwards.insert(
            key.clone(),
            ForwardHandle {
                spec,
                runtime,
                state,
                task,
            },
        );
        Ok(key)
    }

    #[allow(dead_code)]
    pub async fn remove_forward(&self, key: &str) -> Result<()> {
        let Some(handle) = self.forwards.write().await.remove(key) else {
            return Err(anyhow!("forward not found: {}", key));
        };

        handle.runtime.cancel();
        if let Some(task) = handle.task {
            task.abort();
            let _ = task.await;
        }
        if let Some(manager) = &self.rtc_manager {
            if handle.spec.direction == Direction::Serve {
                manager.unpublish_tunnel_target(key).await;
            } else {
                manager.clear_route_pin(key).await;
            }
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub async fn list_forwards(&self) -> Vec<ForwardStatus> {
        let forwards = self.forwards.read().await;
        let mut statuses = forwards
            .iter()
            .map(|(key, handle)| {
                let metrics = handle.runtime.metrics();
                ForwardStatus {
                    key: key.clone(),
                    spec: handle.spec.clone(),
                    active_conns: metrics.active_conns,
                    bytes_in: metrics.bytes_in,
                    bytes_out: metrics.bytes_out,
                    state: handle.state.clone(),
                    peers: handle.runtime.peer_metrics(),
                }
            })
            .collect::<Vec<_>>();
        statuses.sort_by(|a, b| a.key.cmp(&b.key));
        statuses
    }

    async fn spawn_forward(
        &self,
        spec: ForwardSpec,
        key: String,
        runtime: ForwardRuntime,
    ) -> Result<Option<JoinHandle<()>>> {
        let Some(manager) = self.rtc_manager.clone() else {
            return Ok(None);
        };
        let host = crate::tunnel::forward_args::listen_host(&spec.addr);
        let addr = crate::tunnel::forward_args::listen_bind_addr(&host, spec.listen_port);
        let listener = match (spec.proto, spec.listen_port) {
            (Proto::Tcp, -1) => Listener::Tcp(None),
            (Proto::Udp, -1) => Listener::Udp(None),
            (Proto::Tcp, _) => Listener::Tcp(Some(
                tokio::net::TcpListener::bind(&addr)
                    .await
                    .map_err(|e| listen_error(&addr, e))?,
            )),
            (Proto::Udp, _) => Listener::Udp(Some(
                tokio::net::UdpSocket::bind(&addr)
                    .await
                    .map_err(|e| listen_error(&addr, e))?,
            )),
        };
        let authorizer = self.authorizer.clone();
        let state = self.forwards.clone();

        Ok(Some(tokio::spawn(async move {
            // Only Serve forwards publish/serve the tunnel target: a
            // non-empty remote-addr param makes `tcp`/`udp`'s
            // `listen_and_serve_with_target_and_auth` call
            // `publish_tunnel_target`, advertising this node as able to
            // serve `spec.target`. For Connect forwards, `spec.addr` holds
            // the *local* listen address (display-only, see
            // `web::state::local_endpoint`) -- passing it through here would
            // make the requester wrongly advertise itself as a server for
            // the target it's merely connecting to. Pass an empty string
            // instead so only the actual Serve side ever publishes.
            let remote_addr = match spec.direction {
                Direction::Serve => spec.addr.clone(),
                Direction::Connect => String::new(),
            };
            let result = match listener {
                Listener::Tcp(listener) => {
                    tcp::TcpManager::listen_and_serve_with_target_and_auth(
                        manager,
                        listener,
                        remote_addr,
                        spec.target,
                        runtime,
                        authorizer,
                    )
                    .await
                }
                Listener::Udp(socket) => {
                    udp::UdpManager::listen_and_serve_with_target_and_auth(
                        manager,
                        socket,
                        remote_addr,
                        spec.target,
                        runtime,
                        authorizer,
                    )
                    .await
                }
            };

            if let Err(err) = result {
                error!("forward {} failed: {}", key, err);
                if let Some(handle) = state.write().await.get_mut(&key) {
                    handle.state = ForwardState::Error(err.to_string());
                }
            }
        })))
    }
}

enum Listener {
    Tcp(Option<tokio::net::TcpListener>),
    Udp(Option<tokio::net::UdpSocket>),
}

/// Preflight a forward before sending a proposal or replacing another listener.
pub fn check_listen_available(spec: &ForwardSpec) -> Result<()> {
    check_listen_port(spec.proto, &spec.addr, spec.listen_port)
}

/// [`check_listen_available`] for a bare `(proto, addr, port)` triple; binds
/// exactly the address the forward task would (`listen_host` of `addr`).
pub fn check_listen_port(proto: Proto, addr: &str, port: i32) -> Result<()> {
    if port <= 0 {
        return Ok(());
    }
    let host = crate::tunnel::forward_args::listen_host(addr);
    let bind = crate::tunnel::forward_args::listen_bind_addr(&host, port);
    let probe = match proto {
        Proto::Tcp => std::net::TcpListener::bind(&bind).map(drop),
        Proto::Udp => std::net::UdpSocket::bind(&bind).map(drop),
    };
    probe.map_err(|error| listen_error(&bind, error))
}

fn listen_error(bind: &str, error: std::io::Error) -> anyhow::Error {
    match error.kind() {
        std::io::ErrorKind::AddrInUse => {
            anyhow!("{bind} is already in use by another program; choose a different port")
        }
        _ => anyhow!("cannot listen on {bind}: {error}"),
    }
}

/// The next port above `port` (bounded scan) that [`check_listen_port`]
/// accepts, for suggesting an alternative to a busy address.
pub fn suggest_listen_port(proto: Proto, addr: &str, port: i32) -> Option<i32> {
    (port.saturating_add(1)..=port.saturating_add(200).min(65535))
        .find(|&candidate| check_listen_port(proto, addr, candidate).is_ok())
}

#[cfg(test)]
mod tests;
