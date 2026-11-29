//! MCP client for one live provider. Correlation IDs never cross sessions.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

use super::rpc::{self, Error};
use super::transport::{Grant, ProviderIdentity, ProviderLink};

pub(super) const LIST_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const CALL_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const MAX_CALL_TIMEOUT: Duration = Duration::from_secs(120);

pub(super) struct Session {
    /// Process-unique; never reused for a later session of the same owner.
    pub serial: u64,
    pub identity: ProviderIdentity,
    grant: Mutex<Grant>,
    pub closed: CancellationToken,
    pub calls: Semaphore,
    pub writes: Semaphore,
    pub write_uncertain: AtomicBool,
    outgoing: mpsc::Sender<Value>,
    pending: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    pub revisions: watch::Sender<u64>,
    requests: AtomicUsize,
}

struct Pending<'a> {
    session: &'a Session,
    id: String,
}
impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.session
            .pending
            .lock()
            .expect("pending lock")
            .remove(&self.id);
    }
}

impl Session {
    pub fn new(link: &dyn ProviderLink) -> (Arc<Self>, mpsc::Receiver<Value>) {
        let (outgoing, rx) = mpsc::channel(16);
        static SERIAL: AtomicU64 = AtomicU64::new(1);
        let (revisions, _) = watch::channel(0);
        (
            Arc::new(Self {
                serial: SERIAL.fetch_add(1, Ordering::Relaxed),
                identity: link.identity().clone(),
                grant: Mutex::new(link.identity().granted),
                closed: link.closed(),
                calls: Semaphore::new(4),
                writes: Semaphore::new(1),
                write_uncertain: AtomicBool::new(false),
                outgoing,
                pending: Mutex::new(HashMap::new()),
                revisions,
                requests: AtomicUsize::new(0),
            }),
            rx,
        )
    }

    pub fn grant(&self) -> Grant {
        *self.grant.lock().expect("grant lock")
    }
    pub fn set_grant(&self, grant: Grant) {
        *self.grant.lock().expect("grant lock") = grant;
    }

    fn send(&self, value: Value) -> Result<(), Error> {
        if self.closed.is_cancelled() {
            return Err(Error::unknown());
        }
        self.outgoing.try_send(value).map_err(|_| Error::busy())
    }

    // The only receiver for this link. Unsolicited responses and late replies
    // cannot satisfy another session's request, even if their IDs match.
    pub async fn reader(&self, link: &dyn ProviderLink) {
        loop {
            let value = tokio::select! {
                _ = self.closed.cancelled() => break,
                value = link.recv() => match value { Ok(Some(v)) => v, _ => break },
            };
            if !rpc::valid_message(&value) {
                break;
            }
            if let Some(method) = value["method"].as_str() {
                if !value.as_object().unwrap().contains_key("id") {
                    if method == "notifications/tools/list_changed" {
                        self.revisions.send_modify(|n| *n = n.wrapping_add(1));
                    }
                } else if rpc::valid_id(&value["id"]) {
                    let id = value["id"].clone();
                    let response = if method == "ping" {
                        rpc::ok(id, json!({}))
                    } else {
                        Error(-32601, "Method not supported").response(id)
                    };
                    if self.send(response).is_err() {
                        break;
                    }
                } else {
                    break;
                }
                continue;
            }
            let Some(id) = value["id"].as_str() else {
                continue;
            };
            let has_result = value.get("result").is_some();
            let has_error = value.get("error").is_some();
            if has_result == has_error
                || (has_error
                    && (!value["error"]["code"].is_i64() || !value["error"]["message"].is_string()))
            {
                break;
            }
            if let Some(tx) = self.pending.lock().expect("pending lock").remove(id) {
                let _ = tx.send(value);
            }
        }
        self.closed.cancel();
    }

    pub async fn writer(&self, link: &dyn ProviderLink, mut rx: mpsc::Receiver<Value>) {
        loop {
            let value = tokio::select! {
                _ = self.closed.cancelled() => break,
                v = rx.recv() => match v { Some(v) => v, None => break },
            };
            // A queued request whose waiter already timed out or cancelled
            // must not start later merely because the transport became ready.
            if value.get("method").is_some()
                && let Some(id) = value["id"].as_str()
                && !self.pending.lock().expect("pending lock").contains_key(id)
            {
                continue;
            }
            tokio::select! {
                _ = self.closed.cancelled() => break,
                result = link.send(value) => if result.is_err() { break; },
            }
        }
        self.closed.cancel();
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Value, Error> {
        if cancel.is_cancelled() {
            return Err(Error(-32004, "Cancelled before forwarding"));
        }
        if deadline <= Instant::now() {
            return Err(Error(-32003, "Deadline exceeded before forwarding"));
        }
        if self.requests.fetch_add(1, Ordering::Relaxed) >= 4096 {
            self.closed.cancel();
            return Err(Error(-32006, "Provider session request ledger exhausted"));
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .expect("pending lock")
            .insert(id.clone(), tx);
        let pending = Pending {
            session: self,
            id: id.clone(),
        };
        let message = rpc::request(&id, method, params);
        if !rpc::valid_message(&message) {
            return Err(Error::invalid());
        }
        self.send(message)?;
        // Once queued, execution may have begun. Do not claim that a timeout
        // or cancellation means there was no side effect.
        let reply = tokio::select! {
            biased;
            _ = self.closed.cancelled() => Err(Error::unknown()),
            _ = cancel.cancelled() => Err(Error::unknown()),
            reply = timeout_at(deadline, rx) => match reply {
                Ok(Ok(v)) => Ok(v), _ => Err(Error::unknown()),
            },
        };
        drop(pending);
        if reply.is_err() && !self.closed.is_cancelled() {
            let _ = self.send(rpc::notification(
                "notifications/cancelled",
                json!({"requestId":id,"reason":"Gateway stopped waiting"}),
            ));
        }
        reply
    }

    pub async fn initialize(&self) -> Result<(), Error> {
        let response = self.request("initialize", json!({"protocolVersion":rpc::VERSION,"capabilities":{},"clientInfo":{"name":"mistl","version":env!("CARGO_PKG_VERSION")}}), Instant::now()+LIST_TIMEOUT, &self.closed).await?;
        if response["result"]["protocolVersion"] != rpc::VERSION
            || !response["result"]["capabilities"]["tools"].is_object()
        {
            return Err(Error::internal());
        }
        self.send(rpc::notification("notifications/initialized", json!({})))
    }

    pub async fn list(&self) -> Result<Vec<Value>, Error> {
        let deadline = Instant::now() + LIST_TIMEOUT;
        let mut tools = Vec::new();
        let mut cursors = HashSet::new();
        let mut params = json!({});
        // Even empty pages must consume a bounded pagination budget.
        for _ in 0..64 {
            let response = self
                .request("tools/list", params, deadline, &self.closed)
                .await?;
            let result = &response["result"];
            let page = result["tools"].as_array().ok_or_else(Error::internal)?;
            if page.len() + tools.len() > 64 {
                return Err(Error::internal());
            }
            if page
                .iter()
                .any(|tool| serde_json::to_vec(tool).map_or(true, |b| b.len() > 16 * 1024))
            {
                return Err(Error::internal());
            }
            tools.extend(page.iter().cloned());
            match result.get("nextCursor") {
                None => return Ok(tools),
                Some(v) => {
                    let cursor = v
                        .as_str()
                        .filter(|s| !s.is_empty() && s.len() <= 1024)
                        .ok_or_else(Error::internal)?;
                    if !cursors.insert(cursor.to_owned()) {
                        return Err(Error::internal());
                    }
                    params = json!({"cursor":cursor});
                }
            }
        }
        Err(Error::internal())
    }
}
