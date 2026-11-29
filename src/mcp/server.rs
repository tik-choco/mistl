//! Agent-facing MCP stdio session, carried over authenticated IPC. This is
//! deliberately not a daemon command dispatcher.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, mpsc};
use tokio_util::sync::CancellationToken;

use super::{
    Gateway, client,
    registry::Binding,
    rpc::{self, Error},
};

const MAX_COMPLETED: usize = 4096;
const MAX_COMPLETED_BYTES: usize = 1024 * 1024;

/// Request IDs of one agent connection: those in flight and a bounded FIFO
/// of those already answered, so a reused ID is never silently re-executed.
#[derive(Default)]
struct Ids {
    active: HashMap<Value, CancellationToken>,
    done: HashSet<Value>,
    order: VecDeque<(Value, usize)>,
    bytes: usize,
}

impl Ids {
    fn complete(&mut self, id: Value) {
        let size = id.as_str().map_or(8, str::len) + 16;
        if !self.done.insert(id.clone()) {
            return;
        }
        self.order.push_back((id, size));
        self.bytes += size;
        while self.order.len() > MAX_COMPLETED || self.bytes > MAX_COMPLETED_BYTES {
            let (old, size) = self.order.pop_front().expect("nonempty ledger");
            self.done.remove(&old);
            self.bytes -= size;
        }
    }
}

type Active = Arc<Mutex<Ids>>;

/// Answer a request and retire its ID for this connection.
fn respond(
    ids: &Active,
    tx: &mpsc::Sender<Value>,
    closed: &CancellationToken,
    id: Value,
    response: Value,
) -> Result<()> {
    ids.lock().expect("agent pending lock").complete(id);
    enqueue(tx, closed, response)
}

fn list_changed() -> Value {
    rpc::notification("notifications/tools/list_changed", json!({}))
}

fn enqueue(tx: &mpsc::Sender<Value>, closed: &CancellationToken, message: Value) -> Result<()> {
    if tx.try_send(message).is_err() {
        closed.cancel();
        bail!("MCP agent output queue exhausted");
    }
    Ok(())
}

impl Gateway {
    pub(crate) async fn serve<R, W>(
        self: &Arc<Self>,
        mut reader: R,
        mut writer: W,
        _permit: OwnedSemaphorePermit,
    ) -> Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let closed = self.shutdown_token().child_token();
        let _close = closed.clone().drop_guard();
        let active: Active = Arc::default();
        let (tx, mut rx) = mpsc::channel::<Value>(32);
        let initialized = Arc::new(AtomicBool::new(false));
        let mut changes = self.changes();
        let input = async {
            let mut initializing = false;
            // Public name -> binding seen by this connection's tools/list.
            let mut listed: HashMap<String, Binding> = HashMap::new();
            while let Some(line) =
                crate::daemon::ipc::read_line_limited(&mut reader, rpc::MAX_MESSAGE).await?
            {
                let value: Value = match serde_json::from_str(&line) {
                    Ok(value) => value,
                    Err(_) => {
                        enqueue(
                            &tx,
                            &closed,
                            Error(-32700, "Invalid JSON").response(Value::Null),
                        )?;
                        continue;
                    }
                };
                let original = value["id"].clone();
                let has_id = value.get("id").is_some();
                if !rpc::valid_message(&value)
                    || value.get("method").and_then(Value::as_str).is_none()
                    || (has_id && !rpc::valid_id(&original))
                    || value.get("result").is_some()
                    || value.get("error").is_some()
                {
                    enqueue(
                        &tx,
                        &closed,
                        Error(-32600, "Invalid request").response(Value::Null),
                    )?;
                    continue;
                }
                let method = value["method"].as_str().unwrap();
                let params = &value["params"];
                if !has_id {
                    match method {
                        "notifications/initialized" if initializing => {
                            initialized.store(true, Ordering::Release);
                        }
                        "notifications/cancelled" => {
                            if let Some(token) = active
                                .lock()
                                .expect("agent pending lock")
                                .active
                                .get(&params["requestId"])
                            {
                                token.cancel();
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
                {
                    let ids = active.lock().expect("agent pending lock");
                    // Reject duplicate outstanding IDs for this connection only.
                    if ids.active.contains_key(&original) {
                        // A response with the same ID would be ambiguous to the
                        // client, so close rather than complete the wrong call.
                        bail!("duplicate outstanding MCP request ID");
                    }
                    // An answered ID is never executed again; the client gets
                    // an error rather than a second side effect.
                    if ids.done.contains(&original) {
                        drop(ids);
                        enqueue(&tx, &closed, rpc::REUSED_ID.response(original))?;
                        continue;
                    }
                }
                if value.get("params").is_some_and(|p| !p.is_object()) {
                    let response = Error::invalid().response(original.clone());
                    respond(&active, &tx, &closed, original, response)?;
                    continue;
                }
                let result = match method {
                    "initialize"
                        if !initializing
                            && params["protocolVersion"].is_string()
                            && params["capabilities"].is_object()
                            && params["clientInfo"].is_object() =>
                    {
                        initializing = true;
                        Ok(
                            json!({"protocolVersion":rpc::VERSION,"capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"mistl","version":env!("CARGO_PKG_VERSION")}}),
                        )
                    }
                    "initialize" => Err(Error::invalid()),
                    "ping" => Ok(json!({})),
                    _ if !initialized.load(Ordering::Acquire) => {
                        Err(Error(-32600, "MCP session is not initialized"))
                    }
                    "tools/list" => {
                        let cursor = match params.get("cursor") {
                            None => Ok(None),
                            Some(c) => c.as_str().map(Some).ok_or_else(Error::invalid),
                        };
                        cursor
                            .and_then(|c| Ok((c.is_none(), self.list_bound(c)?)))
                            .map(|(fresh, (page, bound))| {
                                // A first page restarts this agent's view; later
                                // pages share its generation and extend it.
                                if fresh {
                                    listed.clear();
                                }
                                listed.extend(bound);
                                page
                            })
                    }
                    "tools/call" => {
                        let Some(name) = params["name"].as_str().filter(|s| s.len() <= 128) else {
                            let response = Error::invalid().response(original.clone());
                            respond(&active, &tx, &closed, original, response)?;
                            continue;
                        };
                        // Only a tool this connection listed, bound to the
                        // owner and publication it saw, may be called.
                        let Some(expected) = listed.get(name).copied() else {
                            let response = rpc::STALE.response(original.clone());
                            respond(&active, &tx, &closed, original, response)?;
                            enqueue(&tx, &closed, list_changed())?;
                            continue;
                        };
                        let arguments = params
                            .get("arguments")
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        let cancel = closed.child_token();
                        {
                            let mut pending = active.lock().expect("agent pending lock");
                            if pending.active.len() >= 32 {
                                drop(pending);
                                let response = Error::busy().response(original.clone());
                                respond(&active, &tx, &closed, original, response)?;
                                continue;
                            }
                            pending.active.insert(original.clone(), cancel.clone());
                        }
                        let gateway = self.clone();
                        let active = active.clone();
                        let name = name.to_owned();
                        let tx = tx.clone();
                        let closed = closed.clone();
                        let id = id.clone();
                        tokio::spawn(async move {
                            let timeout = client::CALL_TIMEOUT;
                            let result = gateway
                                .call(&id, &name, expected, arguments, &cancel, timeout)
                                .await;
                            let stale = result == Err(rpc::STALE);
                            let response = match result {
                                Ok(result) => rpc::ok(original.clone(), result),
                                Err(error) => error.response(original.clone()),
                            };
                            let mut pending = active.lock().expect("agent pending lock");
                            if !closed.is_cancelled() {
                                let response = if rpc::valid_message(&response) {
                                    response
                                } else {
                                    Error::internal().response(original.clone())
                                };
                                let _ = enqueue(&tx, &closed, response);
                                if stale {
                                    let _ = enqueue(&tx, &closed, list_changed());
                                }
                            }
                            pending.active.remove(&original);
                            pending.complete(original);
                        });
                        continue;
                    }
                    _ => Err(Error(-32601, "Method not supported")),
                };
                let response = match result {
                    Ok(result) => rpc::ok(original.clone(), result),
                    Err(e) => e.response(original.clone()),
                };
                respond(&active, &tx, &closed, original, response)?;
            }
            Ok(())
        };
        let output = async {
            loop {
                let message = tokio::select! {
                    biased;
                    value = rx.recv() => match value {Some(v) => v, None => break},
                    changed = changes.changed() => {
                        if changed.is_err() { break; }
                        if !initialized.load(Ordering::Acquire) {continue;}
                        list_changed()
                    }
                };
                let mut bytes = serde_json::to_vec(&message)?;
                bytes.push(b'\n');
                tokio::time::timeout(Duration::from_secs(15), async {
                    writer.write_all(&bytes).await?;
                    writer.flush().await
                })
                .await??;
            }
            Ok(())
        };
        tokio::select! {result = input => result, result = output => result, _ = closed.cancelled() => Ok(())}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_id_ledger_is_bounded_fifo() {
        let mut ids = Ids::default();
        for i in 0..MAX_COMPLETED + 10 {
            ids.complete(json!(i));
        }
        assert_eq!(ids.done.len(), MAX_COMPLETED);
        assert!(!ids.done.contains(&json!(9)) && ids.done.contains(&json!(10)));
        ids.complete(json!(10));
        assert_eq!(ids.order.len(), MAX_COMPLETED);
        // Maximum-length string IDs are bounded by bytes before count.
        let mut ids = Ids::default();
        for i in 0..2000 {
            ids.complete(json!(format!("{i:01024}")));
        }
        assert!(ids.bytes <= MAX_COMPLETED_BYTES && ids.done.len() < 2000);
        assert!(ids.done.contains(&json!(format!("{:01024}", 1999))));
        assert!(!ids.done.contains(&json!(format!("{:01024}", 0))));
    }
}
