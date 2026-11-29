use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{
    Gateway, policy, rpc, schema,
    transport::{Grant, ProviderIdentity, memory},
};

const READ: Grant = Grant {
    read: true,
    write: false,
    destructive: false,
};
const WRITE: Grant = Grant {
    read: true,
    write: true,
    destructive: false,
};

fn tool(name: &str, read: bool) -> Value {
    json!({"name":name,"inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false},"annotations":{"readOnlyHint":read,"destructiveHint":false}})
}

fn identity(namespace: &str, owner: &str, grant: Grant) -> ProviderIdentity {
    ProviderIdentity {
        origin: format!("https://{owner}.example"),
        leaf_did: format!("did:example:{owner}"),
        namespace: namespace.into(),
        granted: grant,
    }
}

struct Fake {
    tools: Arc<Mutex<Vec<Value>>>,
    incoming: mpsc::Receiver<Value>,
    tx: mpsc::Sender<Value>,
    closed: CancellationToken,
}
impl Drop for Fake {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}
impl Fake {
    async fn next(&mut self) -> Value {
        self.incoming.recv().await.unwrap()
    }
    async fn reply(&self, request: &Value, text: &str) {
        self.tx
            .send(rpc::ok(
                request["id"].clone(),
                json!({"content":[{"type":"text","text":text}]}),
            ))
            .await
            .unwrap();
    }
    async fn update(&self, tools: Vec<Value>) {
        *self.tools.lock().unwrap() = tools;
        self.tx
            .send(rpc::notification(
                "notifications/tools/list_changed",
                json!({}),
            ))
            .await
            .unwrap();
    }
}

async fn register(
    g: &Arc<Gateway>,
    identity: ProviderIdentity,
    tools: Vec<Value>,
) -> anyhow::Result<Fake> {
    let (link, mut provider) = memory::pair(identity);
    let catalog = Arc::new(Mutex::new(tools));
    let snapshot = catalog.clone();
    let (tx, incoming) = mpsc::channel(32);
    let fake = Fake {
        tools: catalog,
        incoming,
        tx: provider.tx.clone(),
        closed: provider.closed.clone(),
    };
    tokio::spawn(async move {
        let mut initialized = false;
        loop {
            let Some(req) = (tokio::select! {
                _ = provider.closed.cancelled() => None,
                req = provider.rx.recv() => req,
            }) else {
                break;
            };
            let result = match req["method"].as_str().unwrap() {
                "initialize" => {
                    json!({"protocolVersion":rpc::VERSION,"capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"test","version":"1"}})
                }
                "notifications/initialized" => {
                    initialized = true;
                    continue;
                }
                "tools/list" => {
                    assert!(initialized);
                    let i = req["params"]["cursor"]
                        .as_str()
                        .map_or(0, |s| s.parse::<usize>().unwrap());
                    let tools = snapshot.lock().unwrap();
                    let mut result =
                        json!({"tools":tools.iter().skip(i).take(1).cloned().collect::<Vec<_>>()});
                    if i + 1 < tools.len() {
                        result["nextCursor"] = json!((i + 1).to_string());
                    }
                    result
                }
                "ping" => json!({}),
                "tools/call" | "notifications/cancelled" => {
                    if tx.send(req).await.is_err() {
                        break;
                    }
                    continue;
                }
                _ => panic!("unexpected provider method"),
            };
            if provider
                .tx
                .send(rpc::ok(req["id"].clone(), result))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    g.register(link).await?;
    Ok(fake)
}

struct Agent {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    lists: u64,
}
impl Agent {
    /// The next response for `id`, skipping notifications.
    async fn reply(&mut self, id: Value) -> Value {
        loop {
            let v = self.recv().await;
            if v.get("method").is_none() {
                assert_eq!(v["id"], id);
                return v;
            }
        }
    }
    async fn send(&mut self, msg: Value) {
        let mut bytes = serde_json::to_vec(&msg).unwrap();
        bytes.push(b'\n');
        self.writer.write_all(&bytes).await.unwrap();
    }
    async fn recv(&mut self) -> Value {
        let mut line = String::new();
        assert!(self.reader.read_line(&mut line).await.unwrap() > 0);
        serde_json::from_str(&line).unwrap()
    }
    async fn call(&mut self, id: Value, name: &str) {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":{"text":"private payload"}}})).await;
    }
    async fn list(&mut self) -> Value {
        self.lists += 1;
        let id = json!(format!("list-{}", self.lists));
        self.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/list"}))
            .await;
        loop {
            let v = self.recv().await;
            if v["id"] == id {
                return v["result"]["tools"].clone();
            }
        }
    }
}

async fn agent(g: &Arc<Gateway>) -> Agent {
    let (a, b) = tokio::io::duplex(65536);
    let (reader, writer) = tokio::io::split(a);
    let (r, w) = tokio::io::split(b);
    let permit = g.agent_permit().unwrap();
    let gateway = g.clone();
    tokio::spawn(async move {
        let _ = gateway.serve(BufReader::new(r), w, permit).await;
    });
    let mut a = Agent {
        reader: BufReader::new(reader),
        writer,
        lists: 0,
    };
    a.send(rpc::request("init","initialize",json!({"protocolVersion":rpc::VERSION,"capabilities":{},"clientInfo":{"name":"test","version":"1"}}))).await;
    assert_eq!(a.recv().await["result"]["protocolVersion"], rpc::VERSION);
    a.send(rpc::notification("notifications/initialized", json!({})))
        .await;
    a.send(rpc::request("ping", "ping", json!({}))).await;
    assert_eq!(a.recv().await["id"], "ping");
    // Calls are only accepted for tools this connection has listed.
    a.list().await;
    a
}

fn names(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn join_leave_refresh_and_restart() {
    let g = Arc::new(Gateway::default());
    let first = register(
        &g,
        identity("alpha", "owner", READ),
        vec![tool("a", true), tool("b", true)],
    )
    .await
    .unwrap();
    let second = register(&g, identity("beta", "owner", READ), vec![tool("x", true)])
        .await
        .unwrap();
    let mut a = agent(&g).await;
    assert_eq!(names(&a.list().await), ["alpha__a", "alpha__b", "beta__x"]);
    first.update(vec![tool("c", true)]).await;
    assert_eq!(a.recv().await["method"], "notifications/tools/list_changed");
    assert_eq!(names(&a.list().await), ["alpha__c", "beta__x"]);
    drop(second);
    assert_eq!(a.recv().await["method"], "notifications/tools/list_changed");
    assert_eq!(names(&a.list().await), ["alpha__c"]);
    assert_eq!(g.providers()[0]["namespace"], "alpha");
    let restarted = Gateway::default();
    assert_eq!(restarted.providers(), json!([]));
    assert_eq!(restarted.audit(), json!([]));
    assert_eq!(restarted.list(None).unwrap()["tools"], json!([]));
    g.close();
    assert!(first.closed.is_cancelled());
    assert_eq!(g.providers(), json!([]));
}

#[tokio::test]
async fn namespace_owner_cannot_be_replaced() {
    let g = Arc::new(Gateway::default());
    let original = register(
        &g,
        identity("alpha", "first", READ),
        vec![tool("original", true)],
    )
    .await
    .unwrap();
    for owner in ["other", "first"] {
        assert!(
            register(
                &g,
                identity("alpha", owner, READ),
                vec![tool("replacement", true)]
            )
            .await
            .is_err()
        );
    }
    assert_eq!(names(&g.list(None).unwrap()["tools"]), ["alpha__original"]);
    let mut changes = g.changes();
    drop(original);
    changes.changed().await.unwrap();
    let _replacement = register(
        &g,
        identity("alpha", "other", READ),
        vec![tool("replacement", true)],
    )
    .await
    .unwrap();
    assert_eq!(
        names(&g.list(None).unwrap()["tools"]),
        ["alpha__replacement"]
    );
}

#[tokio::test]
async fn grants_schema_and_minimal_audit() {
    let g = Arc::new(Gateway::default());
    let mut provider = register(
        &g,
        identity("alpha", "owner", READ),
        vec![tool("read", true), tool("write", false)],
    )
    .await
    .unwrap();
    let mut a = agent(&g).await;
    assert_eq!(names(&a.list().await), ["alpha__read"]);
    // An ungranted tool is never listed, so it cannot be bound or called.
    a.call(json!(1), "alpha__write").await;
    assert_eq!(a.recv().await["error"]["code"], -32602);
    assert_eq!(a.recv().await["method"], "notifications/tools/list_changed");
    a.send(rpc::request(
        "bad",
        "tools/call",
        json!({"name":"alpha__read","arguments":{"text":123}}),
    ))
    .await;
    assert_eq!(a.recv().await["error"]["code"], -32602);
    a.call(json!(2), "alpha__read").await;
    let req = provider.next().await;
    assert_eq!(req["params"]["name"], "read");
    provider.reply(&req, "private result").await;
    assert_eq!(
        a.recv().await["result"]["content"][0]["text"],
        "private result"
    );
    let audit = g.audit();
    assert_eq!(audit.as_array().unwrap().len(), 2);
    assert_eq!(audit[0]["outcome"], "error");
    assert_eq!(audit[1]["outcome"], "success");
    assert!(!audit.to_string().contains("private"));
    assert_eq!(audit[1].as_object().unwrap().len(), 4);
}

#[tokio::test]
async fn concurrent_agents_have_distinct_ids_and_provider_scope() {
    let g = Arc::new(Gateway::default());
    let mut first = register(&g, identity("a", "owner", READ), vec![tool("r", true)])
        .await
        .unwrap();
    let second = register(&g, identity("b", "owner", READ), vec![tool("r", true)])
        .await
        .unwrap();
    let mut a = agent(&g).await;
    let mut b = agent(&g).await;
    a.call(json!(7), "a__r").await;
    let r1 = first.next().await;
    b.call(json!(7), "a__r").await;
    let r2 = first.next().await;
    assert_ne!(r1["id"], r2["id"]);
    second.reply(&r1, "wrong provider").await;
    first.reply(&r2, "second").await;
    first.reply(&r1, "first").await;
    assert_eq!(
        a.recv().await,
        json!({"jsonrpc":"2.0","id":7,"result":{"content":[{"type":"text","text":"first"}]}})
    );
    assert_eq!(b.recv().await["result"]["content"][0]["text"], "second");
}

#[tokio::test(start_paused = true)]
async fn cancellation_timeout_and_late_response() {
    let g = Arc::new(Gateway::default());
    let mut provider = register(&g, identity("a", "owner", READ), vec![tool("r", true)])
        .await
        .unwrap();
    let mut a = agent(&g).await;
    a.call(json!(1), "a__r").await;
    let req = provider.next().await;
    a.send(rpc::notification(
        "notifications/cancelled",
        json!({"requestId":1}),
    ))
    .await;
    let cancelled = provider.next().await;
    assert_eq!(cancelled["params"]["requestId"], req["id"]);
    assert_eq!(a.recv().await["error"]["code"], rpc::UNKNOWN);
    provider.reply(&req, "late").await;
    a.call(json!(11), "a__r").await;
    let timed = provider.next().await;
    assert_ne!(req["id"], timed["id"]);
    tokio::time::advance(Duration::from_secs(31)).await;
    let cancelled = provider.next().await;
    assert_eq!(cancelled["params"]["requestId"], timed["id"]);
    assert_eq!(a.recv().await["error"]["code"], rpc::UNKNOWN);
    provider.reply(&timed, "also late").await;
    a.call(json!(2), "a__r").await;
    let next = provider.next().await;
    provider.reply(&next, "current").await;
    assert_eq!(a.recv().await["result"]["content"][0]["text"], "current");
}

#[tokio::test]
async fn provider_disconnect_is_unknown_and_agent_eof_cancels() {
    let g = Arc::new(Gateway::default());
    let mut provider = register(&g, identity("a", "owner", READ), vec![tool("r", true)])
        .await
        .unwrap();
    let mut a = agent(&g).await;
    a.call(json!(1), "a__r").await;
    let req = provider.next().await;
    drop(a);
    assert_eq!(provider.next().await["params"]["requestId"], req["id"]);
    let mut b = agent(&g).await;
    b.call(json!(1), "a__r").await;
    provider.next().await;
    drop(provider);
    let mut unknown = false;
    let mut changed = false;
    for _ in 0..2 {
        let v = b.recv().await;
        if v["method"] == "notifications/tools/list_changed" {
            changed = true;
        }
        if v["error"]["code"] == rpc::UNKNOWN {
            unknown = true;
        }
    }
    assert!(unknown && changed);
    assert_eq!(names(&b.list().await), Vec::<&str>::new());
}

#[tokio::test]
async fn per_provider_limit_and_write_serialization() {
    let g = Arc::new(Gateway::default());
    let mut p = register(
        &g,
        identity("a", "owner", WRITE),
        vec![tool("r", true), tool("w", false)],
    )
    .await
    .unwrap();
    let mut a = agent(&g).await;
    a.call(json!(1), "a__w").await;
    let write = p.next().await;
    a.call(json!(2), "a__w").await;
    assert_eq!(a.recv().await["error"]["code"], -32002);
    let mut reads = Vec::new();
    for i in 3..6 {
        a.call(json!(i), "a__r").await;
        reads.push(p.next().await);
    }
    a.call(json!(6), "a__r").await;
    assert_eq!(a.recv().await["error"]["code"], -32002);
    p.reply(&write, "done").await;
    assert_eq!(a.recv().await["id"], 1);
    for (i, req) in reads.iter().enumerate() {
        p.reply(req, "read").await;
        assert_eq!(a.recv().await["id"], i + 3);
    }
    a.call(json!(7), "a__w").await;
    let req = p.next().await;
    p.reply(&req, "done").await;
    assert_eq!(a.recv().await["id"], 7);
}

#[tokio::test]
async fn invalid_catalog_is_never_published() {
    let g = Arc::new(Gateway::default());
    for tools in [
        vec![tool("bad__name", true)],
        vec![tool("same", true), tool("same", true)],
        vec![
            json!({"name":"bad","inputSchema":{"type":"object","$ref":"https://example.org/schema"}}),
        ],
    ] {
        assert!(
            register(&g, identity("a", "owner", READ), tools)
                .await
                .is_err()
        );
        assert_eq!(g.providers(), json!([]));
        assert_eq!(g.list(None).unwrap()["tools"], json!([]));
    }
}

#[tokio::test]
async fn global_limit_is_shared_by_agents_and_providers() {
    let g = Arc::new(Gateway::default());
    let mut providers = Vec::new();
    for i in 0..9 {
        providers.push(
            register(
                &g,
                identity(&format!("p{i}"), "owner", READ),
                vec![tool("r", true)],
            )
            .await
            .unwrap(),
        );
    }
    let mut a = agent(&g).await;
    let mut b = agent(&g).await;
    for (i, provider) in providers.iter_mut().enumerate().take(8) {
        for j in 0..4 {
            let agent = if i < 4 { &mut a } else { &mut b };
            agent.call(json!(4 * i + j), &format!("p{i}__r")).await;
            provider.next().await;
        }
    }
    b.call(json!(100), "p8__r").await;
    assert_eq!(b.recv().await["error"]["code"], -32002);
}

#[tokio::test]
async fn agent_list_cursor_is_bound_to_catalog_generation() {
    let g = Arc::new(Gateway::default());
    let mut definitions = Vec::new();
    for i in 0..40 {
        let mut t = tool(&format!("tool{i:02}"), true);
        t["description"] = json!("x".repeat(14 * 1024));
        definitions.push(t);
    }
    let provider = register(&g, identity("a", "owner", READ), definitions)
        .await
        .unwrap();
    let page = g.list(None).unwrap();
    let cursor = page["nextCursor"].as_str().unwrap();
    let next = g.list(Some(cursor)).unwrap();
    assert_eq!(
        page["tools"].as_array().unwrap().len() + next["tools"].as_array().unwrap().len(),
        40
    );
    let mut changed = g.changes();
    provider.update(vec![tool("new", true)]).await;
    changed.changed().await.unwrap();
    assert_eq!(g.list(Some(cursor)).unwrap_err().0, -32602);
}

#[tokio::test(start_paused = true)]
async fn initialize_deadline_releases_namespace() {
    let g = Arc::new(Gateway::default());
    let (link, mut provider) = memory::pair(identity("a", "owner", READ));
    let gateway = g.clone();
    let registration = tokio::spawn(async move { gateway.register(link).await });
    assert_eq!(provider.rx.recv().await.unwrap()["method"], "initialize");
    tokio::time::advance(Duration::from_secs(16)).await;
    assert!(registration.await.unwrap().is_err());
    assert!(provider.closed.is_cancelled());
    let _other = register(&g, identity("a", "other", READ), vec![tool("r", true)])
        .await
        .unwrap();
}

#[tokio::test]
async fn catalog_change_during_pagination_discards_old_pages() {
    let g = Arc::new(Gateway::default());
    let (link, mut provider) = memory::pair(identity("a", "owner", READ));
    let gateway = g.clone();
    let registration = tokio::spawn(async move { gateway.register(link).await });
    let init = provider.rx.recv().await.unwrap();
    provider
        .tx
        .send(rpc::ok(
            init["id"].clone(),
            json!({"protocolVersion":rpc::VERSION,"capabilities":{"tools":{"listChanged":true}}}),
        ))
        .await
        .unwrap();
    assert_eq!(
        provider.rx.recv().await.unwrap()["method"],
        "notifications/initialized"
    );
    let page = provider.rx.recv().await.unwrap();
    provider
        .tx
        .send(rpc::ok(
            page["id"].clone(),
            json!({"tools":[tool("old",true)],"nextCursor":"old-cursor"}),
        ))
        .await
        .unwrap();
    let second_page = provider.rx.recv().await.unwrap();
    assert_eq!(second_page["params"]["cursor"], "old-cursor");
    provider
        .tx
        .send(rpc::notification(
            "notifications/tools/list_changed",
            json!({}),
        ))
        .await
        .unwrap();
    provider
        .tx
        .send(rpc::Error::invalid().response(second_page["id"].clone()))
        .await
        .unwrap();
    let fresh = provider.rx.recv().await.unwrap();
    assert_eq!(fresh["method"], "tools/list");
    assert!(fresh["params"].get("cursor").is_none());
    provider
        .tx
        .send(rpc::ok(
            fresh["id"].clone(),
            json!({"tools":[tool("new",true)]}),
        ))
        .await
        .unwrap();
    registration.await.unwrap().unwrap();
    assert_eq!(names(&g.list(None).unwrap()["tools"]), ["a__new"]);
}

#[test]
fn annotations_and_schema_fail_closed() {
    use policy::Risk::{Destructive, Read, Write};
    // Shared rule with the SDK: MCP defaults are readOnlyHint=false and
    // destructiveHint=true, so only explicit booleans lower the risk.
    for (annotations, expected) in [
        (json!(null), Destructive),
        (json!({}), Destructive),
        (json!({"readOnlyHint":true}), Read),
        (json!({"readOnlyHint":true,"destructiveHint":true}), Read),
        (json!({"readOnlyHint":true,"openWorldHint":true}), Read),
        (json!({"readOnlyHint":false}), Destructive),
        (json!({"destructiveHint":true}), Destructive),
        (json!({"destructiveHint":false}), Write),
        (
            json!({"readOnlyHint":false,"destructiveHint":false,"openWorldHint":true}),
            Write,
        ),
    ] {
        let tool = if annotations.is_null() {
            json!({})
        } else {
            json!({"annotations":annotations})
        };
        assert_eq!(policy::risk(&tool), expected, "{tool}");
    }
    assert!(!policy::allowed(READ, policy::risk(&json!({}))));
    assert!(!policy::allowed(
        WRITE,
        policy::risk(&json!({"annotations":{"readOnlyHint":false}}))
    ));
    let s = json!({"type":"object","properties":{"x":{"$ref":"#/$defs/x"}},"required":["x"],"additionalProperties":false,"$defs":{"x":{"type":"integer","minimum":1}}});
    assert!(schema::definition(&s));
    assert!(schema::arguments(&s, &json!({"x":2})));
    assert!(!schema::arguments(&s, &json!({"x":0})));
    assert!(!schema::arguments(&s, &json!({"x":"2"})));
    assert!(!schema::definition(
        &json!({"type":"object","unevaluatedProperties":false})
    ));
}

async fn wait_for(g: &Gateway, done: impl Fn(&Value) -> bool) {
    for _ in 0..500 {
        if done(&g.list(None).unwrap()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("catalog did not reach the expected state");
}

fn digest(definition: &Value) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(
        super::secure::wire::canonical(definition).unwrap(),
    ))
}

#[tokio::test]
async fn call_is_bound_to_listed_owner_and_definition() {
    let g = Arc::new(Gateway::default());
    let mut provider = register(&g, identity("alpha", "owner", READ), vec![tool("r", true)])
        .await
        .unwrap();
    let mut a = agent(&g).await;
    // Normal path: the forwarded call carries the approved definition digest.
    a.call(json!(1), "alpha__r").await;
    let req = provider.next().await;
    assert_eq!(
        req["params"]["_meta"][rpc::DEFINITION_DIGEST],
        digest(&tool("r", true))
    );
    provider.reply(&req, "ok").await;
    assert_eq!(
        a.reply(json!(1)).await["result"]["content"][0]["text"],
        "ok"
    );

    // Same name, changed definition: the listed view is stale.
    let mut changed = tool("r", true);
    changed["description"] = json!("now different");
    provider.update(vec![changed.clone()]).await;
    wait_for(&g, |l| l["tools"][0]["description"] == "now different").await;
    a.call(json!(2), "alpha__r").await;
    let stale = a.reply(json!(2)).await;
    assert_eq!(stale["error"]["code"], -32602);
    assert_eq!(stale["error"]["message"], rpc::STALE.1);
    assert_eq!(a.recv().await["method"], "notifications/tools/list_changed");
    assert!(provider.incoming.try_recv().is_err());
    assert_eq!(g.audit()[1]["outcome"], "stale");
    a.list().await;
    a.call(json!(3), "alpha__r").await;
    let req = provider.next().await;
    assert_eq!(
        req["params"]["_meta"][rpc::DEFINITION_DIGEST],
        digest(&changed)
    );
    provider.reply(&req, "fresh").await;
    assert_eq!(
        a.reply(json!(3)).await["result"]["content"][0]["text"],
        "fresh"
    );

    // Same name and identical definition, but a different owner session.
    drop(provider);
    wait_for(&g, |l| l["tools"].as_array().unwrap().is_empty()).await;
    let mut other = register(&g, identity("alpha", "other", READ), vec![changed.clone()])
        .await
        .unwrap();
    a.call(json!(4), "alpha__r").await;
    assert_eq!(a.reply(json!(4)).await["error"]["message"], rpc::STALE.1);
    assert!(other.incoming.try_recv().is_err());
    a.list().await;
    a.call(json!(5), "alpha__r").await;
    let req = other.next().await;
    other.reply(&req, "other").await;
    assert_eq!(
        a.reply(json!(5)).await["result"]["content"][0]["text"],
        "other"
    );
}

#[tokio::test]
async fn completed_request_ids_cannot_be_reused() {
    let g = Arc::new(Gateway::default());
    let mut provider = register(&g, identity("a", "owner", READ), vec![tool("r", true)])
        .await
        .unwrap();
    let mut a = agent(&g).await;
    a.call(json!("c1"), "a__r").await;
    let req = provider.next().await;
    provider.reply(&req, "first").await;
    assert_eq!(
        a.reply(json!("c1")).await["result"]["content"][0]["text"],
        "first"
    );
    // Reusing an answered call ID never reaches the provider again.
    a.call(json!("c1"), "a__r").await;
    let again = a.reply(json!("c1")).await;
    assert_eq!(again["error"]["code"], -32600);
    assert_eq!(again["error"]["message"], rpc::REUSED_ID.1);
    // Synchronous requests are retired too ("ping" was used during setup).
    a.send(rpc::request("ping", "ping", json!({}))).await;
    assert_eq!(a.reply(json!("ping")).await["error"]["code"], -32600);
    assert!(provider.incoming.try_recv().is_err());
    // Fresh IDs still work, and each connection has its own ledger.
    a.call(json!("c2"), "a__r").await;
    let req = provider.next().await;
    provider.reply(&req, "second").await;
    assert_eq!(
        a.reply(json!("c2")).await["result"]["content"][0]["text"],
        "second"
    );
    let mut b = agent(&g).await;
    b.call(json!("c1"), "a__r").await;
    let req = provider.next().await;
    provider.reply(&req, "other agent").await;
    assert_eq!(
        b.reply(json!("c1")).await["result"]["content"][0]["text"],
        "other agent"
    );
}
