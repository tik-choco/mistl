//! Agent-side MCP client. The daemon owns authorization, validation and
//! per-connection catalog bindings; this client only adapts the tool API.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::mistl_tool::{strip_ansi, truncate_middle};
use super::tools::redact_output;
use super::types::{FunctionSpec, ToolOutput, ToolSpec};

const VERSION: &str = "2025-11-25";
const MAX_MESSAGE: usize = 512 * 1024;
const MAX_CATALOG: usize = 1024;
const MAX_CATALOG_BYTES: usize = 9 * 1024 * 1024;
const MAX_RESULT: usize = 32 * 1024;
const LIST_TIMEOUT: Duration = Duration::from_secs(15);
// Leave room for the Gateway's own 30-second call deadline.
const CALL_TIMEOUT: Duration = Duration::from_secs(45);
const CHANGED: &str = "notifications/tools/list_changed";
const STALE: &str = "Tool catalog changed since tools/list; list tools again";

#[derive(Debug, Clone)]
pub(super) struct Tool {
    pub name: String,
    pub read_only: bool,
    pub spec: ToolSpec,
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn allowed(name: &str, allow: &[String]) -> bool {
    allow.is_empty()
        || allow
            .iter()
            .any(|a| a == name || name.split_once("__").is_some_and(|(ns, _)| a == ns))
}

fn alias(name: &str, used: &HashSet<String>) -> String {
    let prefix: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(42)
        .collect();
    for n in 0u64.. {
        let digest = Sha256::digest(format!("{name}:{n}").as_bytes());
        let candidate = format!("{prefix}_{}", hex::encode(&digest[..10]));
        if !used.contains(&candidate) {
            return candidate;
        }
    }
    unreachable!()
}

/// Reserve every usable public name before assigning aliases. Sorting makes
/// collision resolution independent of provider/page order.
fn catalog(definitions: Vec<Value>, base: &[ToolSpec], allow: &[String]) -> (Vec<Tool>, usize) {
    let mut defs = BTreeMap::new();
    for def in definitions {
        if let Some(name) = def["name"].as_str().filter(|n| allowed(n, allow)) {
            defs.insert(name.to_owned(), def);
        }
    }
    let mut used: HashSet<String> = base.iter().map(|s| s.function.name.clone()).collect();
    let mut natural = HashSet::new();
    for name in defs.keys() {
        if valid_name(name) && !super::tools::is_builtin_name(name) && used.insert(name.clone()) {
            natural.insert(name.clone());
        }
    }
    let mut tools = Vec::new();
    // Include the array delimiters and commas in the same budget as the AI API.
    let mut bytes = serde_json::to_vec(base).expect("serializable tools").len();
    let mut omitted = 0;
    for (name, def) in defs {
        let function_name = if natural.contains(&name) {
            name.clone()
        } else {
            alias(&name, &used)
        };
        used.insert(function_name.clone());
        let spec = ToolSpec {
            kind: "function",
            function: FunctionSpec {
                name: function_name,
                description: def["description"].as_str().unwrap_or("").to_owned(),
                parameters: def["inputSchema"].clone(),
            },
        };
        let size = serde_json::to_vec(&spec).expect("serializable tool").len()
            + usize::from(!base.is_empty() || !tools.is_empty());
        if base.len() + tools.len() >= crate::ai::protocol::MAX_TOOLS
            || bytes + size > crate::ai::protocol::MAX_TOOLS_BYTES
        {
            omitted += 1;
            continue;
        }
        bytes += size;
        tools.push(Tool {
            name,
            read_only: def["annotations"]["readOnlyHint"] == true,
            spec,
        });
    }
    (tools, omitted)
}

/// A single sequential RPC stream. Read notifications even while the model
/// is generating or the user is deciding on approval. Drop the connection
/// on cancelled/timed-out requests so partial frames cannot be reused.
pub(super) struct Client {
    writer: Box<dyn AsyncWrite + Unpin + Send + Sync>,
    reader: JoinHandle<()>,
    responses: mpsc::Receiver<Value>,
    changes: Arc<AtomicU64>,
    listed: Option<u64>,
    next_id: u64,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Client {
    async fn connect() -> Result<Self> {
        let (reader, writer) = crate::daemon::ipc::mcp_attach().await?;
        Self::initialize(reader, writer).await
    }

    pub(super) async fn initialize<R, W>(mut reader: R, writer: W) -> Result<Self>
    where
        R: AsyncBufRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + Sync + 'static,
    {
        let (tx, responses) = mpsc::channel(4);
        let changes = Arc::new(AtomicU64::new(0));
        let changed = changes.clone();
        let reader = tokio::spawn(async move {
            while let Ok(Some(line)) =
                crate::daemon::ipc::read_line_limited(&mut reader, MAX_MESSAGE).await
            {
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    break;
                };
                if value["jsonrpc"] != "2.0" {
                    break;
                }
                if value["method"] == CHANGED {
                    changed.fetch_add(1, Ordering::SeqCst);
                } else if value.get("id").is_some() && tx.try_send(value).is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            writer: Box::new(writer),
            reader,
            responses,
            changes,
            listed: None,
            next_id: 1,
        };
        let response = client
            .request(
                "initialize",
                json!({
                    "protocolVersion":VERSION, "capabilities":{},
                    "clientInfo":{"name":"mistl agent","version":env!("CARGO_PKG_VERSION")}
                }),
                LIST_TIMEOUT,
            )
            .await?;
        if response["result"]["protocolVersion"] != VERSION {
            bail!("MCP initialization failed or protocol version differs");
        }
        tokio::time::timeout(
            LIST_TIMEOUT,
            client.send(json!({
                "jsonrpc":"2.0","method":"notifications/initialized","params":{}
            })),
        )
        .await??;
        Ok(client)
    }

    async fn send(&mut self, value: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        if bytes.len() > MAX_MESSAGE {
            bail!("MCP request exceeds message limit");
        }
        bytes.push(b'\n');
        self.writer.write_all(&bytes).await?;
        self.writer.flush().await?;
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id.to_string();
        self.next_id = self
            .next_id
            .checked_add(1)
            .context("MCP request IDs exhausted")?;
        tokio::time::timeout(timeout, async {
            self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
                .await?;
            let response = self
                .responses
                .recv()
                .await
                .context("MCP connection closed")?;
            if response["id"] != id
                || response.get("result").is_some() == response.get("error").is_some()
            {
                bail!("invalid MCP response");
            }
            Ok(response)
        })
        .await
        .context("MCP request timed out")?
    }

    fn dirty(&self) -> bool {
        self.listed != Some(self.changes.load(Ordering::SeqCst))
    }

    async fn list(&mut self) -> Result<Vec<Value>> {
        // A catalog change may invalidate a pagination cursor. Restart the
        // enumeration, but don't let a rapidly changing catalog stall the LLM.
        for _ in 0..3 {
            if let Some(definitions) = self.list_once().await?
                && !self.dirty()
            {
                return Ok(definitions);
            }
        }
        bail!("MCP catalog changed repeatedly while listing tools")
    }

    async fn list_once(&mut self) -> Result<Option<Vec<Value>>> {
        let changed = self.changes.load(Ordering::SeqCst);
        let mut definitions = Vec::new();
        let mut cursors = HashSet::new();
        let mut params = json!({});
        let mut bytes = 0;
        loop {
            let paginated = params.get("cursor").is_some();
            let response = self.request("tools/list", params, LIST_TIMEOUT).await?;
            if paginated && response["error"]["code"] == -32602 {
                return Ok(None);
            }
            let page = response["result"]["tools"]
                .as_array()
                .context("MCP tools/list failed; list tools again")?;
            bytes += serde_json::to_vec(page)?.len();
            if definitions.len() + page.len() > MAX_CATALOG || bytes > MAX_CATALOG_BYTES {
                bail!("MCP catalog exceeds gateway limits");
            }
            definitions.extend(page.iter().cloned());
            let Some(cursor) = response["result"].get("nextCursor") else {
                break;
            };
            let cursor = cursor.as_str().context("invalid MCP list cursor")?;
            if page.is_empty() || !cursors.insert(cursor.to_owned()) {
                bail!("MCP list cursor did not advance");
            }
            params = json!({"cursor":cursor});
        }
        // A notification racing the list remains dirty for the next inference.
        self.listed = Some(changed);
        Ok(Some(definitions))
    }
}

fn result_output(result: &Value) -> ToolOutput {
    let ok = result["isError"] != true;
    let mut text = if ok {
        String::new()
    } else {
        "error: MCP tool reported isError\n".into()
    };
    text.push_str(
        &json!({
            "content": result["content"],
            "structuredContent": result["structuredContent"],
            "isError": !ok
        })
        .to_string(),
    );
    ToolOutput {
        ok,
        text: bounded_output(&text),
    }
}

fn bounded_output(text: &str) -> String {
    // Reserve room for the truncation marker, and redact before cutting.
    truncate_middle(&redact_output(&strip_ansi(text)), MAX_RESULT - 128)
}

fn failure(text: &str) -> ToolOutput {
    ToolOutput {
        ok: false,
        text: bounded_output(&format!("error: {text}")),
    }
}

#[derive(Default)]
pub(super) struct Session {
    client: Option<Client>,
    definitions: Vec<Value>,
    // Must remain the mapping from the latest inference, even if the
    // transport fails during a batch. Never attach/relist during a call.
    tools: Vec<Tool>,
    failed_this_turn: bool,
    omitted: usize,
}

impl Session {
    pub fn begin_turn(&mut self) {
        self.failed_this_turn = false;
    }

    pub fn disconnect(&mut self) {
        self.client = None;
        self.definitions.clear();
    }

    pub fn tools(&self) -> &[Tool] {
        &self.tools
    }

    pub fn find(&self, name: &str) -> Option<&Tool> {
        self.tools
            .iter()
            .find(|tool| tool.spec.function.name == name)
    }

    pub async fn prepare(
        &mut self,
        base: &[ToolSpec],
        allow: &[String],
        token: &CancellationToken,
    ) -> Option<String> {
        self.prepare_with(base, allow, token, Client::connect).await
    }

    async fn prepare_with<F, Fut>(
        &mut self,
        base: &[ToolSpec],
        allow: &[String],
        token: &CancellationToken,
        connect: F,
    ) -> Option<String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Client>>,
    {
        if self.failed_this_turn {
            self.tools.clear();
            return None;
        }
        let refreshed = tokio::select! {
            biased;
            _ = token.cancelled() => Err(anyhow::anyhow!("cancelled")),
            result = async {
                if self.client.as_ref().is_some_and(|c| c.reader.is_finished()) { self.disconnect(); }
                if self.client.is_none() { self.client = Some(connect().await?); }
                let client = self.client.as_mut().unwrap();
                if client.dirty() {
                    self.definitions = tokio::time::timeout(LIST_TIMEOUT, client.list())
                        .await.context("MCP catalog listing timed out")??;
                }
                Ok::<_, anyhow::Error>(())
            } => result,
        };
        if let Err(e) = refreshed {
            self.disconnect();
            self.tools.clear();
            self.omitted = 0;
            self.failed_this_turn = true;
            return (!token.is_cancelled())
                .then(|| format!("MCP unavailable; continuing without MCP tools: {e:#}"));
        }
        let (tools, omitted) = catalog(self.definitions.clone(), base, allow);
        self.tools = tools;
        let old = std::mem::replace(&mut self.omitted, omitted);
        (omitted > 0 && omitted != old)
            .then(|| format!("MCP: omitted {omitted} tool(s) to fit the AI tool limits"))
    }

    pub async fn call(
        &mut self,
        tool: &Tool,
        args: Value,
        token: &CancellationToken,
    ) -> ToolOutput {
        let Some(client) = self.client.as_mut() else {
            return failure("MCP connection unavailable; use the next tool list");
        };
        if token.is_cancelled() {
            return failure("cancelled");
        }
        let response = tokio::select! {
            biased;
            _ = token.cancelled() => Err(anyhow::anyhow!("cancelled")),
            result = client.request("tools/call", json!({"name":tool.name,"arguments":args}), CALL_TIMEOUT) => result,
        };
        match response {
            Ok(response) if response.get("error").is_some() => {
                let message = response["error"]["message"]
                    .as_str()
                    .unwrap_or("MCP call failed");
                if response["error"]["code"] == -32602 && message == STALE {
                    client.listed = None;
                }
                failure(message)
            }
            Ok(response) => result_output(&response["result"]),
            Err(e) => {
                self.disconnect();
                self.failed_this_turn = true;
                failure(&format!(
                    "MCP call interrupted: {e:#}; execution result unknown, do not automatically retry"
                ))
            }
        }
    }
}

pub(super) fn arguments(text: &str) -> Result<Value> {
    let value: Value = if text.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(text)?
    };
    if !value.is_object() {
        bail!("MCP tool arguments must be a JSON object");
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{
        Gateway, test_provider_pair,
        transport::{Grant, ProviderIdentity},
    };
    use tokio::io::{BufReader, duplex, split};

    fn definition(name: &str, read: bool) -> Value {
        json!({
            "name": name, "description": "Example tool",
            "inputSchema":{"type":"object","properties":{"text":{"type":"string"}}},
            "annotations":{"readOnlyHint":read,"destructiveHint":false}
        })
    }

    fn spec(name: &str) -> ToolSpec {
        ToolSpec {
            kind: "function",
            function: FunctionSpec {
                name: name.into(),
                description: String::new(),
                parameters: json!({"type":"object"}),
            },
        }
    }

    #[test]
    fn names_are_valid_unique_and_order_independent() {
        let dotted = "app__read.file";
        let natural_collision = alias(dotted, &HashSet::new());
        let long = format!("{}__{}", "a".repeat(48), "b".repeat(45));
        let names = [
            dotted,
            "app__plain",
            "app__read_file",
            &long,
            &natural_collision,
            "shell",
        ];
        let definitions: Vec<_> = names.iter().map(|n| definition(n, true)).collect();
        let (first, omitted) = catalog(definitions.clone(), &[spec("shell")], &[]);
        let (second, _) = catalog(
            definitions.into_iter().rev().collect(),
            &[spec("shell")],
            &[],
        );
        let mapping = |tools: &[Tool]| {
            tools
                .iter()
                .map(|t| (t.name.clone(), t.spec.function.name.clone()))
                .collect::<BTreeMap<_, _>>()
        };
        let map = mapping(&first);
        assert_eq!(map, mapping(&second));
        assert_eq!(omitted, 0);
        assert_eq!(map["app__plain"], "app__plain");
        assert_eq!(map[&natural_collision], natural_collision);
        assert_ne!(map[dotted], natural_collision);
        assert_ne!(map["shell"], "shell");
        assert_ne!(map[&long], long);
        assert!(map.values().all(|n| valid_name(n)));
        assert_eq!(map.values().collect::<HashSet<_>>().len(), names.len());
    }

    #[test]
    fn allowlist_matches_original_public_name_or_namespace() {
        let defs = vec![
            definition("app__a", true),
            definition("app__b", true),
            definition("app2__a.b", false),
            definition("app3__a", true),
        ];
        let (tools, omitted) = catalog(defs, &[], &["app".into(), "app2__a.b".into()]);
        assert_eq!(
            tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            ["app2__a.b", "app__a", "app__b"]
        );
        assert_eq!(omitted, 0);
        assert!(!tools[0].read_only);
        assert!(tools[1].read_only);
    }

    #[test]
    fn limits_include_builtin_tools_and_serialized_bytes() {
        let base = vec![spec("shell")];
        let defs = (0..200)
            .map(|i| definition(&format!("app__t{i:03}"), true))
            .collect();
        let (tools, omitted) = catalog(defs, &base, &[]);
        assert_eq!(tools.len() + base.len(), crate::ai::protocol::MAX_TOOLS);
        assert_eq!(omitted, 200 - tools.len());

        let defs = (0..100)
            .map(|i| {
                let mut def = definition(&format!("app__t{i:03}"), true);
                def["description"] = json!("x".repeat(15_000));
                def
            })
            .collect();
        let (tools, omitted) = catalog(defs, &base, &[]);
        let all: Vec<_> = base
            .into_iter()
            .chain(tools.iter().map(|t| t.spec.clone()))
            .collect();
        assert!(serde_json::to_vec(&all).unwrap().len() <= crate::ai::protocol::MAX_TOOLS_BYTES);
        assert!(omitted > 0);
        assert_eq!(tools.len() + omitted, 100);
    }

    #[test]
    fn result_text_is_bounded_and_preserves_fields() {
        let out = result_output(
            &json!({"content":[{"type":"text","text":"hello"}], "structuredContent":{"n":1},"isError":false}),
        );
        assert!(out.ok);
        let parsed: Value = serde_json::from_str(&out.text).unwrap();
        assert_eq!(parsed["content"][0]["text"], "hello");
        assert_eq!(parsed["structuredContent"]["n"], 1);
        assert_eq!(parsed["isError"], false);
        let out = result_output(
            &json!({"content":[{"type":"text","text":"é".repeat(MAX_RESULT)}],"isError":true}),
        );
        assert!(!out.ok);
        assert!(out.text.starts_with("error:"));
        assert!(out.text.contains("truncated"));
        assert!(out.text.len() <= MAX_RESULT);
        assert!(arguments("[]").is_err());
    }

    #[tokio::test]
    async fn missing_daemon_keeps_builtin_tools_and_warns_once_per_turn() {
        let mut session = Session::default();
        let base = [spec("shell")];
        let token = CancellationToken::new();
        let missing = || async { bail!("daemon is not running") };
        let warning = session
            .prepare_with(&base, &[], &token, missing)
            .await
            .unwrap();
        assert!(warning.contains("continuing without MCP tools"));
        assert!(session.tools().is_empty());
        assert!(
            session
                .prepare_with(&base, &[], &token, missing)
                .await
                .is_none()
        );
        assert_eq!(base[0].function.name, "shell");
        session.begin_turn();
        assert!(
            session
                .prepare_with(&base, &[], &token, missing)
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn pagination_restarts_after_an_invalidated_cursor() {
        let (client, server) = duplex(64 * 1024);
        let (sr, mut sw) = split(server);
        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(sr);
            let mut lists = 0;
            while let Some(line) = crate::daemon::ipc::read_line_limited(&mut reader, MAX_MESSAGE)
                .await
                .unwrap()
            {
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = &req["id"];
                let response = match req["method"].as_str().unwrap() {
                    "initialize" => json!({"result":{"protocolVersion":VERSION}}),
                    "notifications/initialized" => continue,
                    "tools/list" => {
                        lists += 1;
                        match lists {
                            1 => {
                                assert!(req["params"].get("cursor").is_none());
                                json!({"result":{"tools":[definition("app__old", true)],"nextCursor":"old-page"}})
                            }
                            2 => {
                                assert_eq!(req["params"]["cursor"], "old-page");
                                json!({"error":{"code":-32602,"message":"invalid cursor"}})
                            }
                            3 => {
                                assert!(req["params"].get("cursor").is_none());
                                json!({"result":{"tools":[definition("app__one", true)],"nextCursor":"new-page"}})
                            }
                            4 => {
                                assert_eq!(req["params"]["cursor"], "new-page");
                                json!({"result":{"tools":[definition("app__two", true)]}})
                            }
                            _ => panic!("unexpected list"),
                        }
                    }
                    method => panic!("unexpected method: {method}"),
                };
                let mut response = response;
                response["jsonrpc"] = json!("2.0");
                response["id"] = id.clone();
                let mut bytes = serde_json::to_vec(&response).unwrap();
                bytes.push(b'\n');
                sw.write_all(&bytes).await.unwrap();
            }
            assert_eq!(lists, 4);
        });
        let (cr, cw) = split(client);
        let mut client = Client::initialize(BufReader::new(cr), cw).await.unwrap();
        let definitions = client.list().await.unwrap();
        assert_eq!(
            definitions
                .iter()
                .map(|def| def["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["app__one", "app__two"]
        );
        assert!(!client.dirty());
        drop(client);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn gateway_list_call_refresh_and_stale_snapshot() {
        let gateway = Arc::new(Gateway::default());
        let (link, mut provider) = test_provider_pair(ProviderIdentity {
            origin: "https://test.example".into(),
            leaf_did: "did:example:test".into(),
            namespace: "app".into(),
            granted: Grant {
                read: true,
                write: true,
                destructive: false,
            },
        });
        let (update_tx, mut update_rx) = mpsc::channel::<Vec<Value>>(1);
        let (calls_tx, mut calls_rx) = mpsc::channel(4);
        let provider_task = tokio::spawn(async move {
            let mut tools = vec![definition("read.file", true), definition("write", false)];
            loop {
                let req = tokio::select! {
                    _ = provider.closed.cancelled() => break,
                    Some(next) = update_rx.recv() => {
                        tools = next;
                        provider.tx.send(json!({"jsonrpc":"2.0","method":CHANGED,"params":{}})).await.unwrap();
                        continue;
                    }
                    Some(req) = provider.rx.recv() => req,
                    else => break,
                };
                let result = match req["method"].as_str().unwrap() {
                    "initialize" => {
                        json!({"protocolVersion":VERSION,"capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"test","version":"1"}})
                    }
                    "notifications/initialized" => continue,
                    "tools/list" => json!({"tools":tools}),
                    "tools/call" => {
                        calls_tx.send(req["params"].clone()).await.unwrap();
                        json!({"content":[{"type":"text","text":"hello"}],"structuredContent":{"value":42}})
                    }
                    "ping" => json!({}),
                    other => panic!("unexpected provider method {other}"),
                };
                if provider
                    .tx
                    .send(json!({"jsonrpc":"2.0","id":req["id"],"result":result}))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        gateway.register(link).await.unwrap();
        let permit = gateway.agent_permit().unwrap();
        let (client, server) = duplex(64 * 1024);
        let (sr, sw) = split(server);
        let g = gateway.clone();
        let gateway_task =
            tokio::spawn(async move { g.serve(BufReader::new(sr), sw, permit).await });
        let (cr, cw) = split(client);

        let mut session = Session::default();
        let token = CancellationToken::new();
        let base = [spec("shell")];
        assert!(
            session
                .prepare_with(&base, &[], &token, || Client::initialize(
                    BufReader::new(cr),
                    cw
                ))
                .await
                .is_none()
        );
        assert_eq!(session.tools().len(), 2);
        let read = session
            .tools()
            .iter()
            .find(|t| t.name == "app__read.file")
            .unwrap()
            .clone();
        assert!(read.read_only);
        assert_ne!(read.name, read.spec.function.name);
        let out = session.call(&read, json!({"text":"x"}), &token).await;
        assert!(out.ok, "{}", out.text);
        let params = calls_rx.recv().await.unwrap();
        assert_eq!(params["name"], "read.file");
        assert_eq!(params["arguments"]["text"], "x");
        assert!(out.text.contains("42"));

        let mut changed = definition("read.file", true);
        changed["description"] = json!("New definition");
        update_tx
            .send(vec![
                changed,
                definition("new", true),
                definition("extra", true),
            ])
            .await
            .unwrap();
        // Wait for the real gateway notification while the inference's
        // original catalog remains fixed.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !session.client.as_ref().unwrap().dirty() || gateway.providers()[0]["tools"] != 3
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let out = session.call(&read, json!({}), &token).await;
        assert!(
            !out.ok && out.text.contains("list tools again"),
            "{}",
            out.text
        );
        assert!(calls_rx.try_recv().is_err());
        assert!(session.tools().iter().any(|t| t.name == "app__write"));
        assert!(
            session
                .prepare_with(&base, &[], &token, || async {
                    bail!("unexpected reconnect")
                })
                .await
                .is_none()
        );
        assert!(session.tools().iter().any(|t| t.name == "app__new"));
        assert!(!session.tools().iter().any(|t| t.name == "app__write"));
        let refreshed = session.find(&read.spec.function.name).unwrap().clone();
        assert_eq!(refreshed.spec.function.description, "New definition");
        assert!(session.call(&refreshed, json!({}), &token).await.ok);
        assert_eq!(calls_rx.recv().await.unwrap()["name"], "read.file");

        // A notification also refreshes the next inference without a stale call.
        update_tx
            .send(vec![definition("last", true)])
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !session.client.as_ref().unwrap().dirty() || gateway.providers()[0]["tools"] != 1
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            session
                .prepare_with(&base, &[], &token, || async {
                    bail!("unexpected reconnect")
                })
                .await
                .is_none()
        );
        assert_eq!(session.tools().len(), 1);
        assert_eq!(session.tools()[0].name, "app__last");
        drop(session);
        gateway.close();
        // The agent side hung up first, so the serve loop may end with a
        // disconnect error; only a panic in the task is a failure here.
        let _ = gateway_task.await.unwrap();
        provider_task.await.unwrap();
    }
}
