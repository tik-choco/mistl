//! Bounded TCP/TLS listener with a small HTTP parser and NIP-01 sessions.
//!
//! Each session owns its subscriptions and one live-event receiver: the relay's
//! broadcast of every event or, with `[nostr] live_index`, its own queue. Guards
//! release connection and subscription counters on every exit path.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{Message, protocol::Role, protocol::WebSocketConfig};
use tracing::debug;

use super::event::Event;
use super::filter::Filter;
use super::subs::{Live, LiveQueue, SessionSubs};
use super::{InterestSource, Origin, Relay, now_secs};

const MAX_HEAD: usize = 8 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
const PING_INTERVAL: Duration = Duration::from_secs(60);
const IDLE_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_PER_IP: usize = 32;
const EVENT_RATE: f64 = 20.0;
const EVENT_BURST: f64 = 100.0;
const QUERY_RATE: f64 = 10.0;
const QUERY_BURST: f64 = 50.0;
const CORS: &str = "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: *\r\nAccess-Control-Allow-Methods: GET, OPTIONS\r\n";

type IpCounts = Arc<Mutex<HashMap<IpAddr, usize>>>;

struct ConnectionGuard {
    relay: Arc<Relay>,
    ips: IpCounts,
    ip: IpAddr,
}

impl ConnectionGuard {
    fn acquire(relay: &Arc<Relay>, ips: &IpCounts, ip: IpAddr) -> Option<Self> {
        let mut counts = ips.lock().unwrap_or_else(|e| e.into_inner());
        if !ip.is_loopback() && counts.get(&ip).copied().unwrap_or(0) >= MAX_PER_IP {
            return None;
        }
        relay
            .connections
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < relay.cfg().max_connections).then(|| n + 1)
            })
            .ok()?;
        if !ip.is_loopback() {
            *counts.entry(ip).or_default() += 1;
        }
        Some(Self {
            relay: relay.clone(),
            ips: ips.clone(),
            ip,
        })
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.relay.connections.fetch_sub(1, Ordering::Relaxed);
        if !self.ip.is_loopback() {
            let mut counts = self.ips.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(n) = counts.get_mut(&self.ip) {
                *n -= 1;
                if *n == 0 {
                    counts.remove(&self.ip);
                }
            }
        }
    }
}

/// Runs until shutdown, closing the listener and all accepted connections.
pub async fn serve(
    relay: Arc<Relay>,
    listener: TcpListener,
    tls: Option<TlsAcceptor>,
    mut shutdown: watch::Receiver<bool>,
) {
    let ips = Arc::new(Mutex::new(HashMap::new()));
    let mut tasks = JoinSet::new();
    let mut rejected = JoinSet::new();
    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            _ = tasks.join_next(), if !tasks.is_empty() => {},
            _ = rejected.join_next(), if !rejected.is_empty() => {},
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(error) => {
                        debug!(%error, "nostr: accept failed");
                        tokio::select! {
                            _ = shutdown.changed() => break,
                            _ = tokio::time::sleep(Duration::from_millis(100)) => continue,
                        }
                    }
                };
                // Replies are small and each is flushed: without this, the second one
                // waits for the client's delayed ACK of the first (40 ms on Linux).
                if let Err(error) = stream.set_nodelay(true) {
                    debug!(%peer, %error, "nostr: could not set TCP_NODELAY");
                }
                let guard = ConnectionGuard::acquire(&relay, &ips, peer.ip());
                let relay = relay.clone();
                let tls = tls.clone();
                let shutdown = shutdown.clone();
                if let Some(guard) = guard {
                    tasks.spawn(async move {
                        let _guard = guard;
                        if let Err(error) = connection(relay, stream, tls, shutdown, false).await {
                            debug!(%peer, %error, "nostr: connection ended");
                        }
                    });
                } else if rejected.len() < MAX_PER_IP {
                    // Rejection handshakes are bounded too, including slow TLS peers.
                    rejected.spawn(async move {
                        let _ = connection(relay, stream, tls, shutdown, true).await;
                    });
                }
            }
        }
    }
    drop(listener);
    while tasks.join_next().await.is_some() {}
    while rejected.join_next().await.is_some() {}
}

async fn connection(
    relay: Arc<Relay>,
    stream: TcpStream,
    tls: Option<TlsAcceptor>,
    mut shutdown: watch::Receiver<bool>,
    rejected: bool,
) -> Result<()> {
    if *shutdown.borrow() {
        return Ok(());
    }
    if let Some(tls) = tls {
        let stream = tokio::select! {
            biased;
            _ = shutdown.changed() => return Ok(()),
            result = timeout(HANDSHAKE_TIMEOUT, tls.accept(stream)) => result??,
        };
        http_connection(relay, stream, shutdown, rejected).await
    } else {
        http_connection(relay, stream, shutdown, rejected).await
    }
}

struct Request {
    method: String,
    headers: HashMap<String, String>,
    leftover: Vec<u8>,
}

async fn read_head<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Request> {
    let mut bytes = Vec::new();
    let end = loop {
        if let Some(i) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            break i + 4;
        }
        if bytes.len() >= MAX_HEAD {
            bail!("HTTP head exceeds 8 KiB");
        }
        let mut chunk = [0u8; 1024];
        let cap = chunk.len().min(MAX_HEAD - bytes.len());
        let n = stream.read(&mut chunk[..cap]).await?;
        if n == 0 {
            bail!("incomplete HTTP head");
        }
        bytes.extend_from_slice(&chunk[..n]);
    };
    let head = std::str::from_utf8(&bytes[..end])?;
    let mut lines = head.split("\r\n");
    let mut request = lines.next().unwrap_or_default().split_whitespace();
    let method = request.next().ok_or_else(|| anyhow!("missing method"))?;
    let path = request.next().ok_or_else(|| anyhow!("missing path"))?;
    let version = request
        .next()
        .ok_or_else(|| anyhow!("missing HTTP version"))?;
    if !path.starts_with('/') || version != "HTTP/1.1" || request.next().is_some() {
        bail!("invalid request line");
    }
    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines.take_while(|line| !line.is_empty()) {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| anyhow!("invalid header"))?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
            || value.bytes().any(|b| b < 32 && b != b'\t' || b == 127)
        {
            bail!("invalid header");
        }
        headers
            .entry(name.to_ascii_lowercase())
            .and_modify(|old| {
                old.push(',');
                old.push_str(value.trim());
            })
            .or_insert_with(|| value.trim().to_string());
    }
    Ok(Request {
        method: method.to_string(),
        headers,
        leftover: bytes[end..].to_vec(),
    })
}

async fn response<S: AsyncWrite + Unpin>(
    stream: &mut S,
    status: &str,
    kind: &str,
    body: &str,
    cors: bool,
) -> Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n",
        body.len(),
        if cors { CORS } else { "" }
    );
    timeout(SEND_TIMEOUT, async {
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body.as_bytes()).await?;
        stream.shutdown().await
    })
    .await??;
    Ok(())
}

async fn http_connection<S: AsyncRead + AsyncWrite + Unpin + Send>(
    relay: Arc<Relay>,
    mut stream: S,
    mut shutdown: watch::Receiver<bool>,
    rejected: bool,
) -> Result<()> {
    // Cancellation covers HTTP reads and writes; upgraded sessions send Close themselves.
    let prepared = async {
        if rejected {
            response(
                &mut stream,
                "503 Service Unavailable",
                "text/plain",
                "Too many connections.",
                false,
            )
            .await?;
            return Ok(None);
        }
        let request = match timeout(HANDSHAKE_TIMEOUT, read_head(&mut stream)).await {
            Ok(Ok(request)) => request,
            _ => {
                response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain",
                    "Invalid HTTP request.",
                    false,
                )
                .await?;
                return Ok(None);
            }
        };
        let header = |name: &str| {
            request
                .headers
                .get(name)
                .map(String::as_str)
                .unwrap_or_default()
        };
        let upgrade = header("upgrade").eq_ignore_ascii_case("websocket");
        if request.method == "GET" && upgrade {
            let key = header("sec-websocket-key");
            if !header("connection")
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
                || header("sec-websocket-version") != "13"
                || STANDARD
                    .decode(key)
                    .map_or(true, |decoded| decoded.len() != 16)
            {
                response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain",
                    "Invalid WebSocket upgrade.",
                    false,
                )
                .await?;
                return Ok(None);
            }
            let mut hash = Sha1::new();
            hash.update(key.as_bytes());
            hash.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
            let accept = STANDARD.encode(hash.finalize());
            let reply = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            timeout(SEND_TIMEOUT, async {
                stream.write_all(reply.as_bytes()).await?;
                stream.flush().await
            })
            .await??;
            return Ok(Some(request.leftover));
        }
        match request.method.as_str() {
            "OPTIONS" => response(&mut stream, "204 No Content", "text/plain", "", true).await?,
            "GET"
                if header("accept")
                    .to_ascii_lowercase()
                    .contains("application/nostr+json") =>
            {
                response(
                    &mut stream,
                    "200 OK",
                    "application/nostr+json",
                    &relay.info_document().to_string(),
                    true,
                )
                .await?;
            }
            "GET" => {
                response(
                    &mut stream,
                    "200 OK",
                    "text/plain",
                    "Please use a Nostr client to connect.",
                    false,
                )
                .await?
            }
            _ => {
                response(
                    &mut stream,
                    "405 Method Not Allowed",
                    "text/plain",
                    "Method not allowed.",
                    false,
                )
                .await?
            }
        }
        Ok::<_, anyhow::Error>(None)
    };
    if *shutdown.borrow() {
        return Ok(());
    }
    let leftover = tokio::select! {
        biased;
        _ = shutdown.changed() => return Ok(()),
        result = prepared => result?,
    };
    if let Some(leftover) = leftover {
        let config = WebSocketConfig::default()
            .max_message_size(Some(relay.cfg().max_event_bytes))
            .max_frame_size(Some(relay.cfg().max_event_bytes));
        let ws = WebSocketStream::from_partially_read(stream, leftover, Role::Server, Some(config))
            .await;
        websocket(relay, ws, shutdown).await?;
    }
    Ok(())
}

async fn close<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut WebSocketStream<S>) {
    let _ = timeout(Duration::from_secs(1), ws.send(Message::Close(None))).await;
}

async fn send<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    message: Message,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<()> {
    if *shutdown.borrow() {
        close(ws).await;
        bail!("relay shutting down");
    }
    tokio::select! {
        biased;
        _ = shutdown.changed() => {
            close(ws).await;
            bail!("relay shutting down");
        }
        result = timeout(SEND_TIMEOUT, ws.send(message)) => { result??; Ok(()) }
    }
}

async fn send_json<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    value: Value,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<()> {
    send(ws, Message::Text(value.to_string().into()), shutdown).await
}

struct Bucket {
    tokens: f64,
    rate: f64,
    burst: f64,
    updated: Instant,
}

impl Bucket {
    fn new(rate: f64, burst: f64) -> Self {
        Self {
            tokens: burst,
            rate,
            burst,
            updated: Instant::now(),
        }
    }
    fn take(&mut self) -> bool {
        let now = Instant::now();
        self.tokens = (self.tokens + now.duration_since(self.updated).as_secs_f64() * self.rate)
            .min(self.burst);
        self.updated = now;
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

/// How new events reach a session, with the state each way needs.
enum Delivery {
    /// Every event, checked against this session's subscriptions (default).
    Broadcast {
        live: broadcast::Receiver<Arc<Event>>,
        subs: HashMap<String, Vec<Filter>>,
    },
    /// Only events the subscription index found (`[nostr] live_index`).
    Indexed(Indexed),
}

enum Received {
    Broadcast(Arc<Event>),
    Indexed(Live),
}

impl Received {
    fn event(&self) -> &Event {
        match self {
            Self::Broadcast(event) => event,
            Self::Indexed(live) => &live.event,
        }
    }
}

struct Indexed {
    relay: Arc<Relay>,
    conn: u64,
    queue: Arc<LiveQueue>,
    subs: SessionSubs,
}

impl Drop for Indexed {
    fn drop(&mut self) {
        self.relay.index.disconnect(self.conn);
    }
}

impl Indexed {
    fn index_req(&mut self, id: &str, filters: &Arc<[Filter]>) -> u32 {
        let key = self.subs.key_for_set(id);
        self.relay.index.set(self.conn, key, filters.clone());
        key
    }

    /// The history for a REQ, and whether its id is new.
    fn snapshot_req(
        &mut self,
        id: &str,
        key: u32,
        filters: Arc<[Filter]>,
        now: u64,
    ) -> (Vec<Event>, bool) {
        let (stored, boundary) =
            self.relay
                .query_with_seq(&filters, self.relay.cfg().max_limit, now);
        // A publish included in the snapshot may still be between insert and dispatch.
        drop(self.relay.order.lock().expect("nostr live order poisoned"));
        let history = if stored.is_empty() || self.queue.is_empty() {
            Default::default()
        } else {
            self.queue.history_ids(&stored, boundary)
        };
        let fresh = self.subs.set(id, key, filters, boundary, history);
        (stored, fresh)
    }
}

impl Delivery {
    fn new(relay: &Arc<Relay>, conn: u64) -> Self {
        if relay.cfg().live_index {
            Self::Indexed(Indexed {
                relay: relay.clone(),
                conn,
                queue: relay.index.connect(conn),
                subs: SessionSubs::default(),
            })
        } else {
            Self::Broadcast {
                live: relay.subscribe(),
                subs: HashMap::new(),
            }
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Broadcast { subs, .. } => subs.len(),
            Self::Indexed(indexed) => indexed.subs.len(),
        }
    }

    fn contains(&self, id: &str) -> bool {
        match self {
            Self::Broadcast { subs, .. } => subs.contains_key(id),
            Self::Indexed(indexed) => indexed.subs.key(id).is_some(),
        }
    }

    fn filters(&self) -> Vec<Filter> {
        match self {
            Self::Broadcast { subs, .. } => subs.values().flatten().cloned().collect(),
            Self::Indexed(indexed) => indexed.subs.filters().cloned().collect(),
        }
    }

    /// Opens or replaces a subscription: its history, and whether its id is new.
    fn open(
        &mut self,
        relay: &Relay,
        id: &str,
        filters: Vec<Filter>,
        now: u64,
    ) -> (Vec<Event>, bool) {
        match self {
            Self::Broadcast { subs, .. } => {
                let stored = relay.query(&filters, relay.cfg().max_limit, now);
                (stored, subs.insert(id.to_string(), filters).is_none())
            }
            Self::Indexed(indexed) => {
                let filters = Arc::from(filters);
                let key = indexed.index_req(id, &filters);
                indexed.snapshot_req(id, key, filters, now)
            }
        }
    }

    fn close(&mut self, id: &str) -> bool {
        match self {
            Self::Broadcast { subs, .. } => subs.remove(id).is_some(),
            Self::Indexed(indexed) => match indexed.subs.close(id) {
                Some(key) => {
                    indexed.relay.index.remove(indexed.conn, key);
                    true
                }
                None => false,
            },
        }
    }

    /// Cancel-safe. `None` once the relay is gone.
    async fn recv(&mut self) -> Option<Received> {
        match self {
            Self::Broadcast { live, .. } => loop {
                match live.recv().await {
                    Ok(event) => return Some(Received::Broadcast(event)),
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        debug!(skipped, "nostr: live receiver lagged")
                    }
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            },
            Self::Indexed(indexed) => {
                let (live, skipped) = indexed.queue.recv().await;
                if skipped != 0 {
                    debug!(skipped, "nostr: live receiver lagged");
                }
                Some(Received::Indexed(live))
            }
        }
    }

    /// The subscriptions that get this event, as they are now.
    fn matching(&mut self, received: &Received) -> Vec<&str> {
        match (self, received) {
            (Self::Broadcast { subs, .. }, Received::Broadcast(event)) => subs
                .iter()
                .filter(|(_, filters)| filters.iter().any(|filter| filter.matches(event)))
                .map(|(id, _)| id.as_str())
                .collect(),
            (Self::Indexed(indexed), Received::Indexed(live)) => indexed.subs.deliveries(live),
            _ => unreachable!("a session never changes its delivery"),
        }
    }
}

struct Session {
    relay: Arc<Relay>,
    /// Interest key of this connection (see `Relay::set_interest`).
    conn: u64,
    delivery: Delivery,
    events: Bucket,
    queries: Bucket,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.relay
            .subscriptions
            .fetch_sub(self.delivery.len(), Ordering::Relaxed);
        self.relay
            .set_interest(InterestSource::Conn(self.conn), &[], None);
    }
}

impl Session {
    fn new(relay: Arc<Relay>) -> Self {
        let conn = relay.next_conn_id();
        Self {
            delivery: Delivery::new(&relay, conn),
            relay,
            conn,
            events: Bucket::new(EVENT_RATE, EVENT_BURST),
            queries: Bucket::new(QUERY_RATE, QUERY_BURST),
        }
    }

    /// Publishes this connection's subscriptions as interest (the relay
    /// keeps only the mirrored kinds).
    fn report_interest(&self) {
        self.relay.set_interest(
            InterestSource::Conn(self.conn),
            &self.delivery.filters(),
            None,
        );
    }

    fn open(&mut self, id: &str, filters: Vec<Filter>, now: u64) -> Vec<Event> {
        let (stored, fresh) = self.delivery.open(&self.relay, id, filters, now);
        if fresh {
            self.relay.subscriptions.fetch_add(1, Ordering::Relaxed);
        }
        self.report_interest();
        stored
    }

    async fn send_live<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        ws: &mut WebSocketStream<S>,
        received: Received,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<()> {
        for id in self.delivery.matching(&received) {
            send_json(ws, json!(["EVENT", id, received.event()]), shutdown).await?;
        }
        Ok(())
    }

    async fn text<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        ws: &mut WebSocketStream<S>,
        text: &str,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<()> {
        let parsed = serde_json::from_str::<Value>(text);
        let Some(parts) = parsed.as_ref().ok().and_then(Value::as_array) else {
            return send_json(
                ws,
                json!(["NOTICE", "error: expected a JSON array"]),
                shutdown,
            )
            .await;
        };
        let verb = parts.first().and_then(Value::as_str).unwrap_or_default();
        let id = parts.get(1).and_then(Value::as_str).unwrap_or_default();
        match verb {
            "EVENT" => {
                let value = parts.get(1).unwrap_or(&Value::Null);
                let id = value.get("id").and_then(Value::as_str).unwrap_or_default();
                let reply = if !self.events.take() {
                    json!(["OK", id, false, "rate-limited: slow down"])
                } else if parts.len() != 2 {
                    json!(["OK", id, false, "invalid: EVENT requires one event"])
                } else {
                    match Event::parse(value) {
                        Ok(event) => {
                            let id = event.id.clone();
                            let result = self.relay.submit(event, &Origin::Client, now_secs());
                            json!(["OK", id, result.accepted, result.message])
                        }
                        Err(error) => {
                            let error = error.to_string();
                            let message = if error.starts_with("invalid:") {
                                error
                            } else {
                                format!("invalid: {error}")
                            };
                            json!(["OK", id, false, message])
                        }
                    }
                };
                send_json(ws, reply, shutdown).await?;
            }
            "REQ" | "COUNT" => {
                let error = if !self.queries.take() {
                    Some("rate-limited: slow down".to_string())
                } else if id.is_empty() || id.chars().count() > 64 {
                    Some("invalid: subscription id must contain 1..64 characters".to_string())
                } else if parts.len() < 3 || parts.len() - 2 > self.relay.cfg().max_filters {
                    Some("invalid: wrong number of filters".to_string())
                } else {
                    None
                };
                if let Some(error) = error {
                    return send_json(ws, json!(["CLOSED", id, error]), shutdown).await;
                }
                let filters: std::result::Result<Vec<_>, _> =
                    parts.iter().skip(2).map(Filter::parse).collect();
                let filters = match filters {
                    Ok(filters) => filters,
                    Err(error) => {
                        return send_json(
                            ws,
                            json!(["CLOSED", id, format!("invalid: {error}")]),
                            shutdown,
                        )
                        .await;
                    }
                };
                if verb == "COUNT" {
                    let n = self.relay.count(&filters, now_secs());
                    return send_json(ws, json!(["COUNT", id, {"count": n}]), shutdown).await;
                }
                if !self.delivery.contains(id)
                    && self.delivery.len() >= self.relay.cfg().max_subscriptions
                {
                    return send_json(
                        ws,
                        json!(["CLOSED", id, "error: too many subscriptions"]),
                        shutdown,
                    )
                    .await;
                }
                let stored = self.open(id, filters, now_secs());
                send_history(ws, id, stored, shutdown).await?;
            }
            "CLOSE" if parts.len() == 2 && parts.get(1).is_some_and(Value::is_string) => {
                if self.delivery.close(id) {
                    self.relay.subscriptions.fetch_sub(1, Ordering::Relaxed);
                    self.report_interest();
                }
            }
            "AUTH" => send_json(ws, json!(["NOTICE", "unsupported: AUTH"]), shutdown).await?,
            _ => {
                send_json(
                    ws,
                    json!(["NOTICE", "error: unknown or malformed command"]),
                    shutdown,
                )
                .await?
            }
        }
        Ok(())
    }
}

async fn send_history<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    id: &str,
    stored: Vec<Event>,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<()> {
    for event in stored {
        send_json(ws, json!(["EVENT", id, event]), shutdown).await?;
    }
    send_json(ws, json!(["EOSE", id]), shutdown).await
}

async fn websocket<S: AsyncRead + AsyncWrite + Unpin + Send>(
    relay: Arc<Relay>,
    mut ws: WebSocketStream<S>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let mut session = Session::new(relay);
    let mut last_received = Instant::now();
    let mut ping = tokio::time::interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
    loop {
        if *shutdown.borrow() {
            close(&mut ws).await;
            return Ok(());
        }
        tokio::select! {
            _ = shutdown.changed() => { close(&mut ws).await; return Ok(()); }
            _ = tokio::time::sleep_until(last_received + IDLE_TIMEOUT) => {
                close(&mut ws).await; return Ok(());
            }
            _ = ping.tick() => send(&mut ws, Message::Ping(Vec::new().into()), &mut shutdown).await?,
            message = ws.next() => {
                let Some(message) = message else { return Ok(()); };
                last_received = Instant::now();
                match message? {
                    Message::Text(text) => session.text(&mut ws, text.as_str(), &mut shutdown).await?,
                    Message::Binary(_) => send_json(&mut ws, json!(["NOTICE", "error: binary messages are unsupported"]), &mut shutdown).await?,
                    Message::Ping(data) => send(&mut ws, Message::Pong(data), &mut shutdown).await?,
                    Message::Close(_) => {
                        let _ = timeout(Duration::from_secs(1), ws.flush()).await;
                        return Ok(());
                    }
                    _ => {},
                }
            }
            received = session.delivery.recv() => {
                let Some(received) = received else { return Ok(()) };
                session.send_live(&mut ws, received, &mut shutdown).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::NostrConfig;
    use crate::nostr::event::test_event;
    use crate::nostr::store::{Store, StoreLimits};
    use futures_util::FutureExt;
    use std::collections::HashSet;
    use std::net::SocketAddr;
    use std::sync::Barrier;
    use tokio::task::JoinHandle;

    type Client = WebSocketStream<TcpStream>;
    const UPGRADE: &str = "GET /any/path HTTP/1.1\r\nHost: localhost\r\nuPgRaDe: WebSocket\r\ncOnNeCtIoN: keep-alive, UpGrAdE\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
    const TEST_NOW: u64 = 1000;

    fn test_relay(cfg: NostrConfig) -> Arc<Relay> {
        Arc::new(Relay::new(
            cfg,
            Store::open(None, StoreLimits { max_events: 1000 }, 0).unwrap(),
            None,
            None,
            None,
        ))
    }

    fn cfg(live_index: bool) -> NostrConfig {
        NostrConfig {
            live_index,
            ..NostrConfig::default()
        }
    }

    impl Session {
        fn indexed(&mut self) -> &mut Indexed {
            let Delivery::Indexed(indexed) = &mut self.delivery else {
                panic!("not using the index");
            };
            indexed
        }
    }

    /// Runs the same test with every event broadcast and with the index.
    macro_rules! on_both_paths {
        ($($name:ident),* $(,)?) => {
            mod broadcast {
                $(#[tokio::test] async fn $name() { super::$name(false).await })*
            }
            mod indexed {
                $(#[tokio::test] async fn $name() { super::$name(true).await })*
            }
        };
    }
    on_both_paths!(
        event_accept_invalid_and_duplicate,
        stored_eose_live_close_and_count,
        subscription_limits_replacement_and_bad_filters,
        malformed_binary_auth_and_ping,
        shutdown_closes_websocket_and_pending_http,
        connection_limit_and_disconnect_cleanup,
        upgrade_preserves_pipelined_frame,
        oversized_websocket_frame_is_disconnected,
        live_events_ignore_filter_limits_and_match_each_subscription,
        mistlib_room_rotation_and_disconnect,
    );

    struct Server {
        relay: Arc<Relay>,
        addr: SocketAddr,
        shutdown: watch::Sender<bool>,
        task: JoinHandle<()>,
    }

    impl Server {
        async fn start(cfg: NostrConfig) -> Self {
            let relay = test_relay(cfg);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (shutdown, rx) = watch::channel(false);
            let task = tokio::spawn(serve(relay.clone(), listener, None, rx));
            Self {
                relay,
                addr,
                shutdown,
                task,
            }
        }

        async fn client(&self) -> Client {
            let mut stream = TcpStream::connect(self.addr).await.unwrap();
            stream.write_all(UPGRADE.as_bytes()).await.unwrap();
            let head = client_head(&mut stream).await;
            assert!(
                head.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
                "{head}"
            );
            assert!(head.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
            assert!(!head.contains("Sec-WebSocket-Extensions"));
            WebSocketStream::from_raw_socket(stream, Role::Client, None).await
        }

        async fn http(&self, request: &str) -> String {
            let mut stream = TcpStream::connect(self.addr).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            // Early rejections can leave unread input and close with a TCP reset
            // on macOS. Read the framed response rather than waiting for EOF.
            let head = client_head(&mut stream).await;
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("Content-Length: "))
                .unwrap()
                .parse::<usize>()
                .unwrap();
            let mut bytes = vec![0; length];
            timeout(Duration::from_secs(3), stream.read_exact(&mut bytes))
                .await
                .unwrap()
                .unwrap();
            format!("{head}{}", String::from_utf8(bytes).unwrap())
        }

        async fn stop(self) {
            let _ = self.shutdown.send(true);
            timeout(Duration::from_secs(3), self.task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(self.relay.connections.load(Ordering::Relaxed), 0);
            assert_eq!(self.relay.subscriptions.load(Ordering::Relaxed), 0);
            assert_eq!(self.relay.index.index_len(), (0, 0, 0));
            assert!(TcpStream::connect(self.addr).await.is_err());
        }
    }

    async fn client_head(stream: &mut TcpStream) -> String {
        timeout(Duration::from_secs(3), async {
            let mut bytes = Vec::new();
            while !bytes.ends_with(b"\r\n\r\n") {
                assert!(bytes.len() < MAX_HEAD);
                bytes.push(stream.read_u8().await.unwrap());
            }
            String::from_utf8(bytes).unwrap()
        })
        .await
        .unwrap()
    }

    async fn write(client: &mut Client, value: Value) {
        client
            .send(Message::Text(value.to_string().into()))
            .await
            .unwrap();
    }

    async fn read<S: AsyncRead + AsyncWrite + Unpin>(client: &mut WebSocketStream<S>) -> Value {
        timeout(Duration::from_secs(3), async {
            loop {
                match client.next().await.unwrap().unwrap() {
                    Message::Text(text) => return serde_json::from_str(text.as_str()).unwrap(),
                    Message::Ping(data) => client.send(Message::Pong(data)).await.unwrap(),
                    frame => panic!("unexpected frame: {frame:?}"),
                }
            }
        })
        .await
        .unwrap()
    }

    async fn publish(client: &mut Client, event: &Event) -> Value {
        write(client, json!(["EVENT", event])).await;
        let reply = read(client).await;
        assert_eq!(reply[0], "OK");
        assert_eq!(reply[1], event.id);
        reply
    }

    #[tokio::test]
    async fn nip11_get() {
        let server = Server::start(NostrConfig::default()).await;
        let reply = server
            .http("GET / HTTP/1.1\r\nHost: localhost\r\naCcEpT: application/nostr+json\r\n\r\n")
            .await;
        let (head, body) = reply.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200 OK"));
        assert!(head.contains("Content-Type: application/nostr+json"));
        assert!(head.contains("Access-Control-Allow-Origin: *"));
        assert!(head.contains("Access-Control-Allow-Headers: *"));
        assert!(head.contains("Access-Control-Allow-Methods: GET, OPTIONS"));
        assert!(head.contains("Connection: close"));
        assert!(head.contains(&format!("Content-Length: {}", body.len())));
        assert_eq!(
            serde_json::from_str::<Value>(body).unwrap()["name"],
            "mistl relay"
        );
        server.stop().await;
    }

    #[tokio::test]
    async fn plain_get_options_and_http_errors() {
        let server = Server::start(NostrConfig::default()).await;
        let reply = server
            .http("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;
        assert!(reply.starts_with("HTTP/1.1 200 OK"));
        assert!(reply.contains("Content-Type: text/plain"));
        assert!(reply.ends_with("Please use a Nostr client to connect."));
        let reply = server
            .http("OPTIONS / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;
        assert!(reply.starts_with("HTTP/1.1 204 No Content"));
        assert!(reply.contains("Access-Control-Allow-Origin: *"));
        assert!(reply.contains("Content-Length: 0"));
        assert!(
            server
                .http("POST / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .starts_with("HTTP/1.1 405")
        );
        assert!(
            server
                .http("invalid\r\n\r\n")
                .await
                .starts_with("HTTP/1.1 400")
        );
        assert!(
            server
                .http(&UPGRADE.replace("Version: 13", "Version: 12"))
                .await
                .starts_with("HTTP/1.1 400")
        );
        assert!(
            server
                .http(&UPGRADE.replace("dGhlIHNhbXBsZSBub25jZQ==", "invalid"))
                .await
                .starts_with("HTTP/1.1 400")
        );
        let oversized = format!("GET / HTTP/1.1\r\nX-Padding: {}", "x".repeat(MAX_HEAD));
        assert!(server.http(&oversized).await.starts_with("HTTP/1.1 400"));
        server.stop().await;
    }

    async fn event_accept_invalid_and_duplicate(live_index: bool) {
        let server = Server::start(cfg(live_index)).await;
        let mut client = server.client().await;
        let event = test_event(&[1; 32], now_secs(), 1, vec![], "hello");
        assert_eq!(
            publish(&mut client, &event).await,
            json!(["OK", event.id, true, ""])
        );
        let duplicate = publish(&mut client, &event).await;
        assert_eq!(duplicate[2], true);
        assert!(duplicate[3].as_str().unwrap().starts_with("duplicate:"));
        write(&mut client, json!(["EVENT", {"id": "bad"}])).await;
        let invalid = read(&mut client).await;
        assert_eq!(invalid[0], "OK");
        assert_eq!(invalid[1], "bad");
        assert_eq!(invalid[2], false);
        assert!(invalid[3].as_str().unwrap().starts_with("invalid:"));
        write(&mut client, json!(["EVENT", {}])).await;
        let invalid = read(&mut client).await;
        assert_eq!(invalid[1], "");
        assert_eq!(invalid[2], false);
        let unseen = test_event(&[1; 32], now_secs(), 1, vec![], "unseen signed event");
        let mut forged = serde_json::to_value(&unseen).unwrap();
        forged["content"] = json!("changed after signing");
        write(&mut client, json!(["EVENT", forged])).await;
        assert_eq!(read(&mut client).await[2], false);
        server.stop().await;
    }

    #[tokio::test]
    async fn consecutive_replies_do_not_wait_for_a_delayed_ack() {
        let server = Server::start(NostrConfig::default()).await;
        let mut client = server.client().await;
        let event = test_event(&[1; 32], now_secs(), 1, vec![], "stored");
        assert_eq!(publish(&mut client, &event).await[2], true);
        // EVENT and EOSE are two writes. The fastest of a few, as the host may be busy.
        let mut fastest = Duration::MAX;
        for _ in 0..10 {
            let start = Instant::now();
            write(&mut client, json!(["REQ", "feed", {"kinds": [1]}])).await;
            assert_eq!(read(&mut client).await[0], "EVENT");
            assert_eq!(read(&mut client).await[0], "EOSE");
            fastest = fastest.min(start.elapsed());
        }
        assert!(fastest < Duration::from_millis(30), "{fastest:?}");
        server.stop().await;
    }

    async fn stored_eose_live_close_and_count(live_index: bool) {
        let server = Server::start(cfg(live_index)).await;
        let mut publisher = server.client().await;
        let first = test_event(&[1; 32], now_secs(), 1, vec![], "stored");
        assert_eq!(publish(&mut publisher, &first).await[2], true);
        let mut subscriber = server.client().await;
        write(
            &mut subscriber,
            json!(["REQ", "feed", {"kinds": [1], "limit": 1}]),
        )
        .await;
        assert_eq!(read(&mut subscriber).await, json!(["EVENT", "feed", first]));
        assert_eq!(read(&mut subscriber).await, json!(["EOSE", "feed"]));
        assert_eq!(server.relay.subscriptions.load(Ordering::Relaxed), 1);
        let live = test_event(&[2; 32], now_secs(), 1, vec![], "live");
        assert_eq!(publish(&mut publisher, &live).await[2], true);
        assert_eq!(read(&mut subscriber).await, json!(["EVENT", "feed", live]));
        write(
            &mut subscriber,
            json!(["COUNT", "total", {"kinds": [1], "limit": 1}]),
        )
        .await;
        assert_eq!(
            read(&mut subscriber).await,
            json!(["COUNT", "total", {"count": 2}])
        );
        write(&mut subscriber, json!(["CLOSE", "feed"])).await;
        // COUNT is a barrier proving CLOSE was processed and sent no reply.
        write(&mut subscriber, json!(["COUNT", "barrier", {}])).await;
        assert_eq!(
            read(&mut subscriber).await,
            json!(["COUNT", "barrier", {"count": 2}])
        );
        assert_eq!(server.relay.subscriptions.load(Ordering::Relaxed), 0);
        let later = test_event(&[2; 32], now_secs(), 1, vec![], "after CLOSE");
        assert_eq!(publish(&mut publisher, &later).await[2], true);
        assert!(
            timeout(Duration::from_millis(100), subscriber.next())
                .await
                .is_err()
        );
        server.stop().await;
    }

    async fn subscription_limits_replacement_and_bad_filters(live_index: bool) {
        let cfg = NostrConfig {
            max_subscriptions: 1,
            max_filters: 1,
            ..cfg(live_index)
        };
        let server = Server::start(cfg).await;
        let mut client = server.client().await;
        write(&mut client, json!(["REQ", "a", {"kinds": [1]}])).await;
        assert_eq!(read(&mut client).await, json!(["EOSE", "a"]));
        write(&mut client, json!(["REQ", "a", {"kinds": [2]}])).await;
        assert_eq!(read(&mut client).await, json!(["EOSE", "a"]));
        assert_eq!(server.relay.subscriptions.load(Ordering::Relaxed), 1);
        write(&mut client, json!(["REQ", "b", {}])).await;
        assert_eq!(
            read(&mut client).await,
            json!(["CLOSED", "b", "error: too many subscriptions"])
        );
        for request in [
            json!(["REQ", "bad", {"kinds": "wrong"}]),
            json!(["COUNT", "bad", {"since": -1}]),
            json!(["REQ", "bad"]),
            json!(["REQ", "bad", {}, {}]),
            json!(["REQ", "", {}]),
            json!(["REQ", "x".repeat(65), {}]),
            json!(["REQ", 12, {}]),
        ] {
            write(&mut client, request).await;
            let reply = read(&mut client).await;
            assert_eq!(reply[0], "CLOSED");
            assert!(reply[2].as_str().unwrap().starts_with("invalid:"));
        }
        let mut publisher = server.client().await;
        let ignored = test_event(&[1; 32], now_secs(), 1, vec![], "old filter");
        publish(&mut publisher, &ignored).await;
        let matched = test_event(&[1; 32], now_secs(), 2, vec![], "new filter");
        publish(&mut publisher, &matched).await;
        assert_eq!(read(&mut client).await, json!(["EVENT", "a", matched]));
        server.stop().await;
    }

    async fn malformed_binary_auth_and_ping(live_index: bool) {
        let server = Server::start(cfg(live_index)).await;
        let mut client = server.client().await;
        for text in [
            "not json",
            "{}",
            "[]",
            "[12]",
            "[\"UNKNOWN\"]",
            "[\"CLOSE\"]",
        ] {
            client.send(Message::Text(text.into())).await.unwrap();
            assert_eq!(read(&mut client).await[0], "NOTICE");
        }
        write(&mut client, json!(["AUTH", {}])).await;
        assert_eq!(
            read(&mut client).await,
            json!(["NOTICE", "unsupported: AUTH"])
        );
        client
            .send(Message::Binary(vec![1, 2].into()))
            .await
            .unwrap();
        assert_eq!(read(&mut client).await[0], "NOTICE");
        client.send(Message::Ping(vec![4, 5].into())).await.unwrap();
        let frame = timeout(Duration::from_secs(3), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(frame, Message::Pong(vec![4, 5].into()));
        server.stop().await;
    }

    async fn shutdown_closes_websocket_and_pending_http(live_index: bool) {
        let server = Server::start(cfg(live_index)).await;
        let mut client = server.client().await;
        write(&mut client, json!(["REQ", "a", {}])).await;
        assert_eq!(read(&mut client).await, json!(["EOSE", "a"]));
        let mut pending = TcpStream::connect(server.addr).await.unwrap();
        pending.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
        // Wait for the pending socket to be counted without depending on a sleep.
        timeout(Duration::from_secs(3), async {
            while server.relay.connections.load(Ordering::Relaxed) != 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        server.shutdown.send(true).unwrap();
        let frame = timeout(Duration::from_secs(3), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(frame, Message::Close(_)));
        let mut byte = [0];
        match timeout(Duration::from_secs(3), pending.read(&mut byte))
            .await
            .unwrap()
        {
            Ok(0) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            other => panic!("pending HTTP connection was not closed: {other:?}"),
        }
        server.stop().await;
    }

    async fn connection_limit_and_disconnect_cleanup(live_index: bool) {
        let cfg = NostrConfig {
            max_connections: 1,
            ..cfg(live_index)
        };
        let server = Server::start(cfg).await;
        let mut client = server.client().await;
        assert_eq!(server.relay.connections.load(Ordering::Relaxed), 1);
        let reply = server
            .http("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;
        assert!(reply.starts_with("HTTP/1.1 503 Service Unavailable"));
        let mut excess = TcpStream::connect(server.addr).await.unwrap();
        excess.write_all(UPGRADE.as_bytes()).await.unwrap();
        assert!(client_head(&mut excess).await.starts_with("HTTP/1.1 503"));
        write(&mut client, json!(["REQ", "a", {}])).await;
        read(&mut client).await;
        client.close(None).await.unwrap();
        drop(client);
        timeout(Duration::from_secs(3), async {
            while server.relay.connections.load(Ordering::Relaxed) != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(server.relay.subscriptions.load(Ordering::Relaxed), 0);
        let _reconnected = server.client().await;
        server.stop().await;
    }

    async fn upgrade_preserves_pipelined_frame(live_index: bool) {
        let server = Server::start(cfg(live_index)).await;
        let mut stream = TcpStream::connect(server.addr).await.unwrap();
        let payload = br#"["COUNT","pipelined",{}]"#;
        let mask = [1u8, 2, 3, 4];
        let mut bytes = UPGRADE.as_bytes().to_vec();
        bytes.extend_from_slice(&[0x81, 0x80 | payload.len() as u8]);
        bytes.extend_from_slice(&mask);
        bytes.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        stream.write_all(&bytes).await.unwrap();
        assert!(client_head(&mut stream).await.starts_with("HTTP/1.1 101"));
        let mut client = WebSocketStream::from_raw_socket(stream, Role::Client, None).await;
        assert_eq!(
            read(&mut client).await,
            json!(["COUNT", "pipelined", {"count": 0}])
        );
        server.stop().await;
    }

    #[test]
    fn per_ip_limit_and_guard_cleanup() {
        let relay = Arc::new(Relay::new(
            NostrConfig {
                max_connections: 100,
                ..NostrConfig::default()
            },
            Store::open(None, StoreLimits { max_events: 1000 }, 0).unwrap(),
            None,
            None,
            None,
        ));
        let ips = Arc::new(Mutex::new(HashMap::new()));
        let remote: IpAddr = "192.0.2.1".parse().unwrap();
        let mut guards = Vec::new();
        for _ in 0..MAX_PER_IP {
            guards.push(ConnectionGuard::acquire(&relay, &ips, remote).unwrap());
        }
        assert!(ConnectionGuard::acquire(&relay, &ips, remote).is_none());
        assert!(ConnectionGuard::acquire(&relay, &ips, "192.0.2.2".parse().unwrap()).is_some());
        drop(guards.pop());
        assert!(ConnectionGuard::acquire(&relay, &ips, remote).is_some());
        drop(guards);
        assert_eq!(relay.connections.load(Ordering::Relaxed), 0);
        assert!(ips.lock().unwrap().is_empty());
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let guards: Vec<_> = (0..40)
            .map(|_| ConnectionGuard::acquire(&relay, &ips, loopback).unwrap())
            .collect();
        assert!(ips.lock().unwrap().is_empty());
        drop(guards);
        assert_eq!(relay.connections.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn token_bucket_burst_refill_and_cap() {
        let mut bucket = Bucket::new(EVENT_RATE, EVENT_BURST);
        for _ in 0..100 {
            assert!(bucket.take());
        }
        assert!(!bucket.take());
        bucket.updated = Instant::now() - Duration::from_millis(100);
        assert!(bucket.take());
        assert!(bucket.take());
        assert!(!bucket.take());
        bucket.updated = Instant::now() - Duration::from_secs(1000);
        assert!(bucket.take());
        assert!(bucket.tokens <= EVENT_BURST - 1.0);
    }

    #[tokio::test]
    async fn rate_limited_protocol_replies() {
        let relay = test_relay(NostrConfig::default());
        let (stream, client_stream) = tokio::io::duplex(4096);
        let mut ws = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
        let mut client = WebSocketStream::from_raw_socket(client_stream, Role::Client, None).await;
        let (_shutdown_tx, mut shutdown) = watch::channel(false);
        let mut session = Session::new(relay.clone());
        session.events = Bucket::new(0.0, 0.0);
        session.queries = Bucket::new(0.0, 0.0);
        session
            .text(&mut ws, r#"["EVENT",{"id":"limited"}]"#, &mut shutdown)
            .await
            .unwrap();
        assert_eq!(
            read(&mut client).await,
            json!(["OK", "limited", false, "rate-limited: slow down"])
        );
        for verb in ["REQ", "COUNT"] {
            session
                .text(
                    &mut ws,
                    &json!([verb, "limited", {}]).to_string(),
                    &mut shutdown,
                )
                .await
                .unwrap();
            assert_eq!(
                read(&mut client).await,
                json!(["CLOSED", "limited", "rate-limited: slow down"])
            );
        }
        drop(session);
        assert_eq!(relay.index.index_len(), (0, 0, 0));
    }

    async fn oversized_websocket_frame_is_disconnected(live_index: bool) {
        let server = Server::start(NostrConfig {
            max_event_bytes: 1024,
            ..cfg(live_index)
        })
        .await;
        let mut client = server.client().await;
        client
            .send(Message::Text("x".repeat(1025).into()))
            .await
            .unwrap();
        let message = timeout(Duration::from_secs(3), client.next())
            .await
            .unwrap();
        assert!(matches!(
            message,
            None | Some(Err(_)) | Some(Ok(Message::Close(_)))
        ));
        server.stop().await;
    }

    async fn live_events_ignore_filter_limits_and_match_each_subscription(live_index: bool) {
        let server = Server::start(cfg(live_index)).await;
        let mut subscriber = server.client().await;
        write(
            &mut subscriber,
            json!(["REQ", "a", {"kinds": [1], "limit": 0}, {"kinds": [1], "limit": 0}]),
        )
        .await;
        assert_eq!(read(&mut subscriber).await, json!(["EOSE", "a"]));
        write(
            &mut subscriber,
            json!(["REQ", "b", {"kinds": [1], "limit": 0}]),
        )
        .await;
        assert_eq!(read(&mut subscriber).await, json!(["EOSE", "b"]));
        assert_eq!(server.relay.subscriptions.load(Ordering::Relaxed), 2);
        let mut publisher = server.client().await;
        let event = test_event(&[1; 32], now_secs(), 1, vec![], "live despite limit zero");
        publish(&mut publisher, &event).await;
        let mut ids = Vec::new();
        for _ in 0..2 {
            let reply = read(&mut subscriber).await;
            assert_eq!(reply[0], "EVENT");
            assert_eq!(reply[2], serde_json::to_value(&event).unwrap());
            ids.push(reply[1].as_str().unwrap().to_string());
        }
        ids.sort();
        assert_eq!(ids, ["a", "b"]);
        assert!(
            timeout(Duration::from_millis(100), subscriber.next())
                .await
                .is_err()
        );
        server.stop().await;
    }

    /// Two clients with mistlib's two subscriptions, over real sockets: REQs are
    /// replaced under the same ids as the scope rotates, then one disconnects.
    async fn mistlib_room_rotation_and_disconnect(live_index: bool) {
        let server = Server::start(cfg(live_index)).await;
        let window = |own: &str, buckets: std::ops::Range<u32>| {
            let scopes: Vec<_> = buckets.clone().map(|b| format!("scope{b}")).collect();
            let targets: Vec<_> = std::iter::once(own.to_owned())
                .chain(buckets.map(|b| format!("sentinel{b}")))
                .collect();
            let since = now_secs() - 600;
            [
                json!(["REQ", "disc", {"kinds": [25049], "since": since, "#d": scopes}]),
                json!(["REQ", "msg", {"kinds": [25050], "since": since, "#d": scopes, "#p": targets}]),
            ]
        };
        let mut serial = 0;
        let mut signal = |kind, bucket: u32, to: Option<&str>| {
            serial += 1;
            let mut tags = vec![vec!["d".into(), format!("scope{bucket}")]];
            tags.extend(to.map(|to| vec!["p".into(), to.into()]));
            test_event(&[1; 32], now_secs(), kind, tags, &serial.to_string())
        };
        let (mut a, mut b) = (server.client().await, server.client().await);
        let mut publisher = server.client().await;
        for start in [0, 1] {
            // The second round replaces both REQs; the ids stay the same.
            for (client, own) in [(&mut a, "a"), (&mut b, "b")] {
                for request in window(own, start..start + 3) {
                    let id = request[1].clone();
                    write(client, request).await;
                    assert_eq!(read(client).await, json!(["EOSE", id]));
                }
            }
            assert_eq!(server.relay.subscriptions.load(Ordering::Relaxed), 4);
            let shared = start + 2;
            let directed = signal(25050, shared, Some("a"));
            let to_room = signal(25050, shared, Some(&format!("sentinel{shared}")));
            let ad = signal(25049, shared, None);
            let outside = signal(25049, start + 3, None);
            for event in [&directed, &outside, &to_room, &ad] {
                assert_eq!(publish(&mut publisher, event).await[2], true);
            }
            assert_eq!(read(&mut a).await, json!(["EVENT", "msg", directed]));
            for client in [&mut a, &mut b] {
                assert_eq!(read(client).await, json!(["EVENT", "msg", to_room]));
                assert_eq!(read(client).await, json!(["EVENT", "disc", ad]));
            }
        }
        // A scope that rotated out no longer arrives.
        publish(&mut publisher, &signal(25049, 0, None)).await;
        drop(a);
        timeout(Duration::from_secs(3), async {
            while server.relay.subscriptions.load(Ordering::Relaxed) != 2 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        let last = signal(25049, 3, None);
        publish(&mut publisher, &last).await;
        assert_eq!(read(&mut b).await, json!(["EVENT", "disc", last]));
        drop(b);
        server.stop().await;
    }

    #[tokio::test]
    async fn live_index_is_off_by_default_and_then_unused() {
        let server = Server::start(NostrConfig::default()).await;
        let mut client = server.client().await;
        write(&mut client, json!(["REQ", "all", {}])).await;
        assert_eq!(read(&mut client).await, json!(["EOSE", "all"]));
        let event = test_event(&[1; 32], now_secs(), 1, vec![], "live");
        submit_now(&server.relay, &event);
        assert_eq!(read(&mut client).await, json!(["EVENT", "all", event]));
        assert_eq!(server.relay.index.index_len(), (0, 0, 0));
        assert_eq!(
            serde_json::to_value(server.relay.index.stats()).unwrap()["dispatched"],
            0
        );
        server.stop().await;
    }

    fn submit_now(relay: &Relay, event: &Event) {
        assert!(
            relay
                .submit(event.clone(), &Origin::Client, now_secs())
                .fresh
        );
    }

    fn install(session: &mut Session, id: &str, filter: Value) -> Vec<Event> {
        session.open(id, vec![Filter::parse(&filter).unwrap()], TEST_NOW)
    }

    fn submit_fresh(relay: &Relay, event: &Event) {
        let submitted = relay.submit(event.clone(), &Origin::Client, TEST_NOW);
        assert!(submitted.accepted && submitted.fresh, "{submitted:?}");
    }

    fn take_live(session: &mut Session) -> Live {
        let (live, skipped) = session
            .indexed()
            .queue
            .recv()
            .now_or_never()
            .expect("queued live event");
        assert_eq!(skipped, 0);
        live
    }

    async fn duplex_client() -> (
        WebSocketStream<tokio::io::DuplexStream>,
        WebSocketStream<tokio::io::DuplexStream>,
    ) {
        let (server, client) = tokio::io::duplex(8192);
        (
            WebSocketStream::from_raw_socket(server, Role::Server, None).await,
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
        )
    }

    async fn drain_live<S: AsyncRead + AsyncWrite + Unpin>(
        session: &mut Session,
        ws: &mut WebSocketStream<S>,
        shutdown: &mut watch::Receiver<bool>,
    ) {
        while !session.indexed().queue.is_empty() {
            let live = Received::Indexed(take_live(session));
            session.send_live(ws, live, shutdown).await.unwrap();
        }
    }

    #[tokio::test]
    async fn websocket_loop_routes_only_registered_subscriptions_and_cleans_up() {
        let relay = test_relay(NostrConfig {
            max_subscriptions: 1,
            ..cfg(true)
        });
        let (ws, mut client) = duplex_client().await;
        let (_tx, shutdown) = watch::channel(false);
        let task = tokio::spawn(websocket(relay.clone(), ws, shutdown));
        for request in [
            r#"["REQ","feed",{"kinds":[25049]},{"kinds":[25049]}]"#,
            r#"["REQ","rejected",{"kinds":[25050]}]"#,
        ] {
            client.send(Message::Text(request.into())).await.unwrap();
        }
        assert_eq!(read(&mut client).await, json!(["EOSE", "feed"]));
        assert_eq!(
            read(&mut client).await,
            json!(["CLOSED", "rejected", "error: too many subscriptions"])
        );
        assert_eq!(relay.index.index_len(), (1, 1, 0));

        let ignored = test_event(&[1; 32], 1, 25050, vec![], "rejected kind");
        let accepted = test_event(&[1; 32], 2, 25049, vec![], "registered kind");
        submit_fresh(&relay, &ignored);
        submit_fresh(&relay, &accepted);
        assert_eq!(read(&mut client).await, json!(["EVENT", "feed", accepted]));
        client.send(Message::Close(None)).await.unwrap();
        assert!(matches!(client.next().await, Some(Ok(Message::Close(_)))));
        timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(relay.index.index_len(), (0, 0, 0));
        assert_eq!(relay.subscriptions.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn fresh_req_delivers_snapshot_history_then_postsnapshot_live() {
        let relay = test_relay(cfg(true));
        let mut session = Session::new(relay.clone());
        let filters = Arc::from([Filter::default()]);
        let key = session.indexed().index_req("feed", &filters);
        let stored = test_event(&[1; 32], 1, 1, vec![], "stored before snapshot");
        let ephemeral = test_event(&[1; 32], 2, 25049, vec![], "ephemeral before snapshot");
        submit_fresh(&relay, &stored);
        submit_fresh(&relay, &ephemeral);
        let (history, fresh) = session
            .indexed()
            .snapshot_req("feed", key, filters, TEST_NOW);
        assert!(fresh);
        let after = test_event(&[1; 32], 3, 25050, vec![], "accepted before EOSE");
        submit_fresh(&relay, &after);

        let (mut ws, mut client) = duplex_client().await;
        let (_tx, mut shutdown) = watch::channel(false);
        send_history(&mut ws, "feed", history, &mut shutdown)
            .await
            .unwrap();
        drain_live(&mut session, &mut ws, &mut shutdown).await;
        for expected in [
            json!(["EVENT", "feed", stored]),
            json!(["EOSE", "feed"]),
            json!(["EVENT", "feed", after]),
        ] {
            assert_eq!(read(&mut client).await, expected);
        }
        assert!(client.next().now_or_never().is_none());
    }

    #[tokio::test]
    async fn overwrite_deduplicates_only_history_that_was_sent() {
        let older = test_event(&[1; 32], 1, 1, vec![], "older");
        let newer = test_event(&[1; 32], 2, 1, vec![], "newer");
        let both = test_event(&[1; 32], 3, 25050, vec![], "matches both");
        let old_only = test_event(&[1; 32], 4, 25049, vec![], "matches old only");
        for limit in [0, 1, 2] {
            let relay = test_relay(cfg(true));
            let mut session = Session::new(relay.clone());
            assert!(install(&mut session, "feed", json!({"limit": 0})).is_empty());
            for event in [&older, &newer, &both, &old_only] {
                submit_fresh(&relay, event);
            }
            let (mut ws, mut client) = duplex_client().await;
            let (_tx, mut shutdown) = watch::channel(false);
            session
                .text(
                    &mut ws,
                    &json!(["REQ", "feed", {"kinds":[1, 25050], "limit": limit}]).to_string(),
                    &mut shutdown,
                )
                .await
                .unwrap();
            drain_live(&mut session, &mut ws, &mut shutdown).await;
            for event in [&newer, &older].into_iter().take(limit) {
                assert_eq!(read(&mut client).await, json!(["EVENT", "feed", event]));
            }
            assert_eq!(read(&mut client).await, json!(["EOSE", "feed"]));
            for event in [&older, &newer].into_iter().take(2 - limit).chain([&both]) {
                assert_eq!(read(&mut client).await, json!(["EVENT", "feed", event]));
            }
            assert!(client.next().now_or_never().is_none());
            assert_eq!(relay.subscriptions.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn close_then_req_with_the_same_id_starts_a_new_origin() {
        let relay = test_relay(cfg(true));
        let mut session = Session::new(relay.clone());
        let (mut ws, mut client) = duplex_client().await;
        let (_tx, mut shutdown) = watch::channel(false);
        assert!(install(&mut session, "feed", json!({"kinds": [25049]})).is_empty());
        let stale = test_event(&[1; 32], 1, 25049, vec![], "queued before close");
        submit_fresh(&relay, &stale);
        session
            .text(&mut ws, r#"["CLOSE","feed"]"#, &mut shutdown)
            .await
            .unwrap();
        assert_eq!(relay.index.index_len(), (1, 0, 0));
        session
            .text(
                &mut ws,
                r#"["REQ","feed",{"kinds":[25049]}]"#,
                &mut shutdown,
            )
            .await
            .unwrap();
        let fresh = test_event(&[1; 32], 2, 25049, vec![], "published after reopening");
        submit_fresh(&relay, &fresh);
        drain_live(&mut session, &mut ws, &mut shutdown).await;
        assert_eq!(read(&mut client).await, json!(["EOSE", "feed"]));
        assert_eq!(read(&mut client).await, json!(["EVENT", "feed", fresh]));
        assert!(client.next().now_or_never().is_none());
    }

    fn signaling_event(kind: u32, scope: &str, recipient: Option<&str>, content: &str) -> Event {
        let mut tags = vec![vec!["d".into(), scope.into()]];
        if let Some(recipient) = recipient {
            tags.push(vec!["p".into(), recipient.into()]);
        }
        test_event(&[1; 32], 1, kind, tags, content)
    }

    fn install_window(session: &mut Session, own: &str, scopes: [&str; 3], sentinels: [&str; 3]) {
        let recipients = [&[own], sentinels.as_slice()].concat();
        assert!(install(session, "discovery", json!({"kinds":[25049], "#d": scopes})).is_empty());
        assert!(
            install(
                session,
                "signals",
                json!({
                    "kinds":[25050], "#d": scopes, "#p": recipients
                })
            )
            .is_empty()
        );
    }

    fn expect_delivery(session: &mut Session, event: &Event, sub: &str) {
        let live = take_live(session);
        assert_eq!(*live.event, *event);
        assert_eq!(session.indexed().subs.deliveries(&live), [sub]);
    }

    #[test]
    fn mistlib_window_rotation_keeps_shared_scopes_and_routes_recipients() {
        let relay = test_relay(cfg(true));
        let keys: Vec<_> = (2..5)
            .map(|n| crate::nostr::event::test_pubkey(&[n; 32]))
            .collect();
        let sentinels = ["sentinel-prev", "sentinel-now", "sentinel-next"];
        let mut members: Vec<_> = keys
            .iter()
            .map(|own| {
                let mut session = Session::new(relay.clone());
                install_window(&mut session, own, ["prev", "now", "next"], sentinels);
                session
            })
            .collect();
        let mut outsider = Session::new(relay.clone());
        install_window(
            &mut outsider,
            "outsider",
            ["other-a", "other-b", "other-c"],
            ["a", "b", "c"],
        );

        let directed = signaling_event(25050, "now", Some(&keys[0]), "directed");
        submit_fresh(&relay, &directed);
        expect_delivery(&mut members[0], &directed, "signals");
        assert!(
            members[1..]
                .iter_mut()
                .all(|session| session.indexed().queue.is_empty())
        );

        let discovery = signaling_event(25049, "now", None, "shared discovery");
        let sentinel = signaling_event(25050, "next", Some(sentinels[2]), "shared signal");
        let past = signaling_event(25050, "prev", Some(sentinels[0]), "old scope");
        for event in [&discovery, &sentinel, &past] {
            submit_fresh(&relay, event);
        }
        let during = signaling_event(25049, "next", None, "during rotation");
        for (i, (session, own)) in members.iter_mut().zip(&keys).enumerate() {
            install_window(
                session,
                own,
                ["now", "next", "future"],
                [sentinels[1], sentinels[2], "sentinel-future"],
            );
            if i == 0 {
                submit_fresh(&relay, &during);
            }
        }

        let future = signaling_event(25050, "future", Some("sentinel-future"), "new scope");
        submit_fresh(&relay, &future);
        for member in &mut members {
            expect_delivery(member, &discovery, "discovery");
            expect_delivery(member, &sentinel, "signals");
            let live = take_live(member);
            assert_eq!(*live.event, past);
            assert!(member.indexed().subs.deliveries(&live).is_empty());
            expect_delivery(member, &during, "discovery");
            expect_delivery(member, &future, "signals");
            assert!(member.indexed().queue.is_empty());
        }
        assert!(outsider.indexed().queue.is_empty());
    }

    #[test]
    fn disconnect_races_with_dispatch_and_removes_only_its_own_entries() {
        let relay = test_relay(cfg(true));
        let mut leaving = Session::new(relay.clone());
        let mut remaining = Session::new(relay.clone());
        for session in [&mut leaving, &mut remaining] {
            install(session, "scope", json!({"kinds": [25049], "#d": ["room"]}));
            install(session, "fallback", json!({"#d": ["room"]}));
        }
        let left_queue = leaving.indexed().queue.clone();
        let events: Vec<_> = (0..32)
            .map(|i| signaling_event(25049, "room", None, &i.to_string()))
            .collect();
        let barrier = Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                for event in &events {
                    submit_fresh(&relay, event);
                }
            });
            barrier.wait();
            drop(leaving);
        });
        assert_eq!(relay.index.index_len(), (1, 1, 1));
        assert_eq!(relay.subscriptions.load(Ordering::Relaxed), 2);
        let mut left = 0;
        while !left_queue.is_empty() {
            let (item, skipped) = left_queue.recv().now_or_never().unwrap();
            assert_eq!(skipped, 0);
            assert_eq!(*item.event, events[left]);
            left += 1;
        }
        let marker = signaling_event(25049, "room", None, "after disconnect");
        submit_fresh(&relay, &marker);
        assert!(left_queue.is_empty());
        for event in events.iter().chain([&marker]) {
            let item = take_live(&mut remaining);
            assert_eq!(*item.event, *event);
            let mut deliveries = remaining.indexed().subs.deliveries(&item);
            deliveries.sort_unstable();
            assert_eq!(deliveries, ["fallback", "scope"]);
        }
        drop(remaining);
        assert_eq!(relay.index.index_len(), (0, 0, 0));
    }

    #[test]
    fn concurrent_signed_publishers_and_req_generations_keep_order_and_coverage() {
        let relay = test_relay(cfg(true));
        let mut broadcast = relay.subscribe();
        let mut client = Session::new(relay.clone());
        let mut observer = Session::new(relay.clone());
        let filter = json!({"kinds": [1, 25049, 25050]});
        assert!(install(&mut client, "feed", filter.clone()).is_empty());
        assert!(install(&mut observer, "feed", filter.clone()).is_empty());

        let events: Vec<_> = (0..300)
            .map(|i| {
                test_event(
                    &[1; 32],
                    i,
                    [1, 25049, 25050][i as usize % 3],
                    vec![],
                    "concurrent",
                )
            })
            .collect();
        let mut delivered = HashMap::new();
        let mut last_seq = 0;
        let mut record = |session: &mut Session, history: Vec<Event>| {
            let mut generation = HashSet::new();
            let mut add = |event: &Event| {
                assert!(
                    generation.insert(event.id.clone()),
                    "duplicate in REQ generation: {}",
                    event.id
                );
                *delivered.entry(event.id.clone()).or_insert(0) += 1;
            };
            for event in &history {
                add(event);
            }
            while !session.indexed().queue.is_empty() {
                let item = take_live(session);
                assert_eq!(item.seq, last_seq + 1);
                last_seq = item.seq;
                if !session.indexed().subs.deliveries(&item).is_empty() {
                    add(&item.event);
                }
            }
        };

        for batch in events.chunks(25) {
            let barrier = Barrier::new(5);
            std::thread::scope(|scope| {
                for chunk in batch.chunks(7) {
                    let barrier = &barrier;
                    let relay = &relay;
                    scope.spawn(move || {
                        barrier.wait();
                        for event in chunk {
                            submit_fresh(relay, event);
                        }
                    });
                }
                barrier.wait();
                let history = install(&mut client, "feed", filter.clone());
                record(&mut client, history);
            });
            let history = install(&mut client, "feed", filter.clone());
            record(&mut client, history);
        }
        assert_eq!(last_seq, 300);
        assert_eq!(delivered.len(), 300);
        for event in &events {
            if event.kind == 1 {
                assert!(delivered[&event.id] >= 1);
            } else {
                assert_eq!(delivered[&event.id], 1);
            }
        }
        for seq in 1..=300 {
            let item = take_live(&mut observer);
            assert_eq!(item.seq, seq);
            assert_eq!(item.event, broadcast.try_recv().unwrap());
            assert_eq!(observer.indexed().subs.deliveries(&item), ["feed"]);
        }
        assert!(observer.indexed().queue.is_empty());
        assert!(broadcast.try_recv().is_err());
    }
}
