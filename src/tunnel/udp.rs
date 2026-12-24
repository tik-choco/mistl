//! UDP forwarding over the tunnel's `TunnelMessage` data channel.
//!
//! Ported near-verbatim from the standalone `p2p` crate's `udp.rs` /
//! `udp/*.rs`. See `src/tunnel/tcp.rs`'s module doc for the shared notes on
//! import-path rewrites and the handler-registration API assumption (this
//! module doesn't register `on_tunnel_open`/`on_tunnel_close`/lifecycle
//! hooks -- UDP forwarding is connectionless and relies only on the
//! per-target message handler plus its own idle-timeout cleanup loop).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::net::UdpSocket;
use tokio::sync::RwLock;

use crate::net::session::AuthenticatedPeer;
use crate::tunnel::auth::{SharedAuthorizer, allow_all};
use crate::tunnel::forward_runtime::{ForwardPeerRuntime, ForwardRuntime};
use crate::tunnel::rtc::{RTCManager, TunnelMessage};

pub mod lifecycle;
pub mod local;
pub mod tunnel;

#[cfg(test)]
mod tests;

use lifecycle::{forward_key, spawn_handler_cleanup};

pub const UDP_TIMEOUT: Duration = Duration::from_secs(30);
pub const TUNNEL_READY_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_UDP_SIZE: usize = 65535;
pub const CLEANUP_INTERVAL: Duration = Duration::from_secs(10);
pub const RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// Per-peer cap on serve-side UDP sessions (established plus awaiting
/// authorization), and on packets queued for one session while its
/// authorization is in flight.
pub const MAX_UDP_SESSIONS_PER_PEER: usize = 64;
pub const MAX_PENDING_UDP_PACKETS: usize = 32;

struct UdpConn {
    target_conn: Option<Arc<UdpSocket>>,
    last_seen: Instant,
    peer_id: String,
    metrics: ForwardPeerRuntime,
    client_addr: Option<std::net::SocketAddr>,
    /// DID this session was approved for (serve side, DID-verified peers
    /// only). Payloads whose sender no longer maps to it are dropped; see
    /// `auth::binding_holds`.
    auth: Option<AuthenticatedPeer>,
}

/// A serve-side session whose authorization is still in flight.
struct PendingUdp {
    peer_id: String,
    auth: Option<AuthenticatedPeer>,
    queued: Vec<Vec<u8>>,
}

pub struct UdpManager {
    rtc_manager: RTCManager,
    conns: Arc<RwLock<HashMap<String, UdpConn>>>,
    remote_addr: String,
    pending: Arc<tokio::sync::Mutex<HashMap<String, PendingUdp>>>,
    local_socket: Arc<RwLock<Option<std::sync::Weak<UdpSocket>>>>,
    target: String,
    runtime: ForwardRuntime,
    authorizer: SharedAuthorizer,
}

impl UdpManager {
    #[allow(dead_code)]
    pub async fn listen_and_serve(
        rtc_manager: RTCManager,
        listen_port: i32,
        remote_addr: String,
    ) -> Result<()> {
        let target = if remote_addr.is_empty() {
            format!("udp:{}", listen_port)
        } else {
            forward_key("udp", &remote_addr)
        };
        Self::listen_and_serve_with_target(
            rtc_manager,
            listen_port,
            remote_addr,
            target,
            ForwardRuntime::new(),
        )
        .await
    }

    pub async fn listen_and_serve_with_target(
        rtc_manager: RTCManager,
        listen_port: i32,
        remote_addr: String,
        target: String,
        runtime: ForwardRuntime,
    ) -> Result<()> {
        let listener = if listen_port == -1 {
            None
        } else {
            Some(UdpSocket::bind(format!("127.0.0.1:{listen_port}")).await?)
        };
        Self::listen_and_serve_with_target_and_auth(
            rtc_manager,
            listener,
            remote_addr,
            target,
            runtime,
            allow_all(),
        )
        .await
    }

    pub async fn listen_and_serve_with_target_and_auth(
        rtc_manager: RTCManager,
        listener: Option<UdpSocket>,
        remote_addr: String,
        target: String,
        runtime: ForwardRuntime,
        authorizer: SharedAuthorizer,
    ) -> Result<()> {
        let mgr = Arc::new(Self {
            rtc_manager: rtc_manager.clone(),
            conns: Arc::new(RwLock::new(HashMap::new())),
            pending: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            remote_addr,
            local_socket: Arc::new(RwLock::new(None)),
            target: target.clone(),
            runtime,
            authorizer,
        });

        let (msg_tx, mut msg_rx) =
            tokio::sync::mpsc::unbounded_channel::<(AuthenticatedPeer, Vec<u8>)>();
        let mgr_msg = mgr.clone();
        let msg_runtime = mgr.runtime.clone();
        tokio::spawn(async move {
            while let Some((from, data)) = msg_rx.recv().await {
                if msg_runtime.is_cancelled() {
                    break;
                }
                mgr_msg.on_tunnel_message(from, &data).await;
            }
        });

        let msg_runtime = mgr.runtime.clone();
        let handler_id = rtc_manager
            .on_tunnel_message_for(target.clone(), move |peer_id, data| {
                if msg_runtime.is_cancelled() {
                    return;
                }
                let _ = msg_tx.send((peer_id, data));
            })
            .await;
        spawn_handler_cleanup(rtc_manager.clone(), mgr.runtime.clone(), handler_id);
        if !mgr.remote_addr.is_empty() {
            rtc_manager.publish_tunnel_target(&target).await;
        }

        let mgr_cleanup = mgr.clone();
        tokio::spawn(async move { mgr_cleanup.cleanup_loop().await });
        if let Some(socket) = listener {
            // The controller owns the reader task. Cancelling and awaiting
            // that task releases the port even if callbacks still hold mgr.
            let socket = Arc::new(socket);
            *mgr.local_socket.write().await = Some(Arc::downgrade(&socket));
            mgr.read_local_packets(socket).await;
        }
        Ok(())
    }

    async fn on_tunnel_message(self: &Arc<Self>, from: AuthenticatedPeer, data: &[u8]) {
        let tm: TunnelMessage = match serde_json::from_slice(data) {
            Ok(m) => m,
            Err(_) => return,
        };
        if tm.msg_type == "data" {
            self.handle_data(from, &tm).await;
        }
    }

    async fn send_to(&self, peer_id: &str, msg: &TunnelMessage) -> Result<()> {
        let data = serde_json::to_vec(msg)?;
        self.rtc_manager.send_tunnel_to(peer_id, data).await?;
        Ok(())
    }
}
