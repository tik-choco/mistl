use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch};
use tokio::time::{Instant, timeout};
use tokio_util::sync::CancellationToken;

use super::client::{self, Session};
use super::policy::{self, Risk};
use super::rpc::{self, Error};
use super::{schema, secure::wire, transport::ProviderLink};
use sha2::{Digest, Sha256};

const MAX_PROVIDERS: usize = 32;
const MAX_TOOLS: usize = 1024;
const MAX_CATALOG_BYTES: usize = 8 * 1024 * 1024;
const MAX_DEFINITION: usize = 16 * 1024;
const MAX_AUDIT: usize = 1024;

struct Route {
    session: Arc<Session>,
    definition: Value,
    /// SHA-256 (hex) of the canonical approved definition, sent with calls.
    digest: String,
    local_name: String,
    bytes: usize,
    risk: Risk,
    revision: u64,
    /// Gateway-wide publication counter; a new value for every publication.
    generation: u64,
}

impl Route {
    fn binding(&self) -> Binding {
        Binding {
            session: self.session.serial,
            generation: self.generation,
        }
    }
}

/// What an agent connection saw for one public name in `tools/list`: the
/// owning provider session and the catalog publication it belonged to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Binding {
    session: u64,
    generation: u64,
}

#[derive(Default)]
struct Catalog {
    // Reservations include the initialization handshake, preventing a race
    // between competing sessions claiming the same namespace.
    sessions: HashMap<String, Arc<Session>>,
    routes: BTreeMap<String, Arc<Route>>,
    registered: HashSet<String>,
}

pub struct Gateway {
    catalog: Mutex<Catalog>,
    changed: watch::Sender<u64>,
    publications: AtomicU64,
    audit: Mutex<VecDeque<Value>>,
    calls: Semaphore,
    agents: Arc<Semaphore>,
    shutdown: CancellationToken,
}

impl Default for Gateway {
    fn default() -> Self {
        let (changed, _) = watch::channel(0);
        Self {
            catalog: Mutex::new(Catalog::default()),
            changed,
            publications: AtomicU64::new(1),
            audit: Mutex::new(VecDeque::new()),
            calls: Semaphore::new(32),
            agents: Arc::new(Semaphore::new(16)),
            shutdown: CancellationToken::new(),
        }
    }
}

pub(super) fn namespace_valid(s: &str) -> bool {
    (1..=48).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn public_name(namespace: &str, local: &str) -> Option<String> {
    if !namespace_valid(namespace)
        || !(1..=45).contains(&local.len())
        || local.contains("__")
        || !local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return None;
    }
    Some(format!("{namespace}__{local}"))
}

struct Registration {
    gateway: Arc<Gateway>,
    session: Arc<Session>,
}
impl Drop for Registration {
    fn drop(&mut self) {
        self.session.closed.cancel();
        self.gateway.remove(&self.session);
    }
}

impl Gateway {
    /// Reap a signalled disconnect even before its supervisor next runs.
    fn prune_closed(&self, catalog: &mut Catalog) {
        catalog
            .sessions
            .retain(|_, session| !session.closed.is_cancelled());
        let before = catalog.registered.len();
        catalog
            .registered
            .retain(|ns| catalog.sessions.contains_key(ns));
        if before != catalog.registered.len() {
            catalog.routes.retain(|_, route| {
                catalog
                    .sessions
                    .get(&route.session.identity.namespace)
                    .is_some_and(|s| Arc::ptr_eq(s, &route.session))
            });
            self.changed.send_modify(|n| *n = n.wrapping_add(1));
        }
    }

    pub fn close(&self) {
        self.shutdown.cancel();
        let mut catalog = self.catalog.lock().expect("catalog lock");
        for session in catalog.sessions.values() {
            session.closed.cancel();
        }
        *catalog = Catalog::default();
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    pub(super) fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    pub(crate) fn agent_permit(&self) -> Option<OwnedSemaphorePermit> {
        if self.shutdown.is_cancelled() {
            return None;
        }
        self.agents.clone().try_acquire_owned().ok()
    }

    pub(super) fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// Attach a previously authenticated provider. All sessions, including
    /// another session of the same owner, must wait for the live owner to
    /// disconnect before claiming its namespace. No persistent state.
    pub async fn register(self: &Arc<Self>, link: Arc<dyn ProviderLink>) -> Result<()> {
        let (session, rx) = Session::new(link.as_ref());
        let identity = &session.identity;
        if !namespace_valid(&identity.namespace)
            || identity.origin.is_empty()
            || identity.origin.len() > 2048
            || identity.leaf_did.is_empty()
            || identity.leaf_did.len() > 2048
            || session.closed.is_cancelled()
        {
            bail!("invalid provider identity or grant");
        }
        {
            let mut catalog = self.catalog.lock().expect("catalog lock");
            self.prune_closed(&mut catalog);
            if self.shutdown.is_cancelled() {
                bail!("gateway is closed");
            }
            if catalog.sessions.contains_key(&identity.namespace) {
                bail!("namespace already has a live session");
            }
            if catalog.sessions.len() >= MAX_PROVIDERS {
                bail!("provider limit reached");
            }
            catalog
                .sessions
                .insert(identity.namespace.clone(), session.clone());
        }
        let registration = Registration {
            gateway: self.clone(),
            session: session.clone(),
        };
        let (ready, waiter) = oneshot::channel();
        tokio::spawn(async move {
            let _registration = registration;
            let gateway = &_registration.gateway;
            let io = session.clone();
            let read_link = link.clone();
            tokio::spawn(async move {
                io.reader(read_link.as_ref()).await;
            });
            let io = session.clone();
            let write_link = link.clone();
            tokio::spawn(async move {
                io.writer(write_link.as_ref(), rx).await;
            });
            let mut revision = session.revisions.subscribe();
            let started = async {
                session
                    .initialize()
                    .await
                    .map_err(|e| anyhow::anyhow!(e.1))?;
                let ping = session.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = ping.closed.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_secs(10)) => {},
                        }
                        let reply = ping
                            .request(
                                "ping",
                                json!({}),
                                Instant::now() + Duration::from_secs(15),
                                &ping.closed,
                            )
                            .await;
                        if !reply.is_ok_and(|v| v["result"].is_object()) {
                            ping.closed.cancel();
                            break;
                        }
                    }
                });
                gateway
                    .refresh(&session, link.as_ref(), &mut revision)
                    .await
            }
            .await;
            if started.is_err() {
                drop(_registration);
                let _ = ready.send(started);
                return;
            }
            if ready.send(Ok(())).is_err() {
                return;
            }
            loop {
                tokio::select! {
                    _ = session.closed.cancelled() => break,
                    changed = revision.changed() => {
                        gateway.unpublish(&session);
                        if changed.is_err() || gateway.refresh(&session, link.as_ref(), &mut revision).await.is_err() { break; }
                    }
                }
            }
        });
        waiter.await?
    }

    async fn refresh(
        &self,
        session: &Arc<Session>,
        link: &dyn ProviderLink,
        revision: &mut watch::Receiver<u64>,
    ) -> Result<()> {
        for _ in 0..4 {
            let generation = *revision.borrow_and_update();
            let tools = timeout(client::LIST_TIMEOUT, session.list()).await?;
            // Hold the revision's read lock across publication; a change
            // received during pagination invalidates the entire snapshot.
            if *revision.borrow() != generation {
                continue;
            }
            let tools = tools.map_err(|e| anyhow::anyhow!(e.1))?;
            let publication = self.publications.fetch_add(1, Ordering::Relaxed);
            let routes = Self::prepare_routes(session, tools.clone(), generation, publication)?;
            let grant = tokio::select! {
                _ = session.closed.cancelled() => bail!("provider disconnected"),
                result = link.authorize_catalog(&tools) => result?,
            };
            let latest = revision.borrow();
            if *latest != generation {
                continue;
            }
            session.set_grant(grant);
            return self.publish(session, routes);
        }
        bail!("provider catalog changed during review")
    }

    fn unpublish(&self, session: &Arc<Session>) {
        let mut catalog = self.catalog.lock().expect("catalog lock");
        catalog
            .routes
            .retain(|_, r| !Arc::ptr_eq(&r.session, session));
        if catalog.registered.remove(&session.identity.namespace) {
            self.changed.send_modify(|n| *n = n.wrapping_add(1));
        }
    }

    fn prepare_routes(
        session: &Arc<Session>,
        tools: Vec<Value>,
        revision: u64,
        generation: u64,
    ) -> Result<BTreeMap<String, Arc<Route>>> {
        let mut routes = BTreeMap::new();
        for tool in tools {
            let name = tool["name"]
                .as_str()
                .and_then(|n| public_name(&session.identity.namespace, n));
            let Some(name) = name else {
                bail!("invalid tool name");
            };
            let bytes = serde_json::to_vec(&tool)?.len();
            if bytes > MAX_DEFINITION
                || !schema::definition(&tool["inputSchema"])
                || ["title", "description"]
                    .iter()
                    .any(|k| tool.get(k).is_some_and(|v| !v.is_string()))
                || tool.get("_meta").is_some_and(|v| !v.is_object())
                || tool
                    .get("outputSchema")
                    .is_some_and(|s| !schema::definition(s))
                || tool.get("annotations").is_some_and(|a| {
                    !a.is_object()
                        || [
                            "readOnlyHint",
                            "destructiveHint",
                            "openWorldHint",
                            "idempotentHint",
                        ]
                        .iter()
                        .any(|k| a.get(k).is_some_and(|v| !v.is_boolean()))
                        || a.get("title").is_some_and(|v| !v.is_string())
                })
            {
                bail!("invalid or unsupported tool definition");
            }
            let local_name = tool["name"].as_str().unwrap().to_owned();
            let risk = policy::risk(&tool);
            let digest = hex::encode(Sha256::digest(wire::canonical(&tool)?));
            let route = Arc::new(Route {
                session: session.clone(),
                definition: tool,
                digest,
                local_name,
                bytes,
                risk,
                revision,
                generation,
            });
            if routes.insert(name, route).is_some() {
                bail!("duplicate tool name");
            }
        }
        Ok(routes)
    }

    fn publish(&self, session: &Arc<Session>, routes: BTreeMap<String, Arc<Route>>) -> Result<()> {
        let mut catalog = self.catalog.lock().expect("catalog lock");
        if session.closed.is_cancelled()
            || !catalog
                .sessions
                .get(&session.identity.namespace)
                .is_some_and(|s| Arc::ptr_eq(s, session))
        {
            bail!("provider disconnected");
        }
        let other = catalog
            .routes
            .values()
            .filter(|r| !Arc::ptr_eq(&r.session, session));
        if other.clone().count() + routes.len() > MAX_TOOLS
            || other.chain(routes.values()).map(|r| r.bytes).sum::<usize>() > MAX_CATALOG_BYTES
        {
            bail!("gateway catalog limit reached");
        }
        catalog
            .routes
            .retain(|_, r| !Arc::ptr_eq(&r.session, session));
        catalog.routes.extend(routes);
        catalog
            .registered
            .insert(session.identity.namespace.clone());
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
        Ok(())
    }

    fn remove(&self, session: &Arc<Session>) {
        let mut catalog = self.catalog.lock().expect("catalog lock");
        let ns = &session.identity.namespace;
        if catalog
            .sessions
            .get(ns)
            .is_some_and(|s| Arc::ptr_eq(s, session))
        {
            catalog.sessions.remove(ns);
            catalog
                .routes
                .retain(|_, r| !Arc::ptr_eq(&r.session, session));
            if catalog.registered.remove(ns) {
                self.changed.send_modify(|n| *n = n.wrapping_add(1));
            }
        }
    }

    pub fn providers(&self) -> Value {
        let mut catalog = self.catalog.lock().expect("catalog lock");
        self.prune_closed(&mut catalog);
        let mut rows = Vec::new();
        for ns in &catalog.registered {
            let s = &catalog.sessions[ns];
            if s.closed.is_cancelled() {
                continue;
            }
            let id = &s.identity;
            let short = if id.leaf_did.chars().count() > 24 {
                format!(
                    "{}…{}",
                    id.leaf_did.chars().take(12).collect::<String>(),
                    id.leaf_did
                        .chars()
                        .rev()
                        .take(8)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect::<String>()
                )
            } else {
                id.leaf_did.clone()
            };
            rows.push(json!({"origin":id.origin,"did":short,"namespace":ns,"tools":catalog.routes.values().filter(|r| Arc::ptr_eq(&r.session,s)).count(),"grant":s.grant()}));
        }
        rows.sort_by(|a, b| a["namespace"].as_str().cmp(&b["namespace"].as_str()));
        json!(rows)
    }

    pub fn audit(&self) -> Value {
        json!(*self.audit.lock().expect("audit lock"))
    }

    fn record(&self, agent: &str, name: &str, outcome: &str) {
        let mut audit = self.audit.lock().expect("audit lock");
        if audit.len() == MAX_AUDIT {
            audit.pop_front();
        }
        // Do not persist arguments, results, provider errors or credentials.
        audit.push_back(json!({"time_ms":chrono::Utc::now().timestamp_millis(),"agent":agent,"tool":name,"outcome":outcome}));
    }

    pub(super) fn list(&self, cursor: Option<&str>) -> Result<Value, Error> {
        self.list_bound(cursor).map(|(page, _)| page)
    }

    /// One `tools/list` page plus the binding of every listed tool, which the
    /// agent connection must present again when calling it.
    pub(super) fn list_bound(
        &self,
        cursor: Option<&str>,
    ) -> Result<(Value, Vec<(String, Binding)>), Error> {
        let mut catalog = self.catalog.lock().expect("catalog lock");
        self.prune_closed(&mut catalog);
        let generation = *self.changed.borrow();
        let offset = match cursor {
            None => 0,
            Some(cursor) => {
                let (g, n) = cursor.split_once(':').ok_or_else(Error::invalid)?;
                if g.parse::<u64>().ok() != Some(generation) {
                    return Err(Error::invalid());
                }
                n.parse::<usize>().map_err(|_| Error::invalid())?
            }
        };
        let routes = catalog
            .routes
            .iter()
            .filter(|(_, r)| policy::allowed(r.session.grant(), r.risk));
        let count = routes.clone().count();
        if offset > count {
            return Err(Error::invalid());
        }
        let mut tools = Vec::new();
        let mut bound = Vec::new();
        let mut bytes = 0;
        for (name, route) in routes.skip(offset) {
            let mut definition = route.definition.clone();
            definition["name"] = json!(name);
            bytes += route.bytes + name.len() + 1;
            if bytes > rpc::MAX_MESSAGE - 4096 {
                break;
            }
            tools.push(definition);
            bound.push((name.clone(), route.binding()));
        }
        let next = offset + tools.len();
        let mut result = json!({"tools":tools});
        if next < count {
            result["nextCursor"] = json!(format!("{generation}:{next}"));
        }
        Ok((result, bound))
    }

    /// Call `name` only if it is still the exact tool the agent listed:
    /// `expected` is the binding returned with that `tools/list` page.
    pub(super) async fn call(
        &self,
        agent: &str,
        name: &str,
        expected: Binding,
        arguments: Value,
        cancel: &CancellationToken,
        timeout: Duration,
    ) -> Result<Value, Error> {
        let _work = crate::daemon::activity::begin(crate::daemon::activity::MCP);
        let deadline = Instant::now() + timeout.min(client::MAX_CALL_TIMEOUT);
        let result = self
            .invoke(name, expected, arguments, cancel, deadline)
            .await;
        let outcome = match &result {
            Ok(v) if v["isError"] == true => "tool_error",
            Ok(_) => "success",
            Err(e) if *e == rpc::STALE => "stale",
            Err(Error(-32001, _)) => "denied",
            Err(Error(-32002, _)) => "busy",
            Err(Error(-32004, _)) => "cancelled",
            Err(Error(-32003, _)) => "timeout",
            Err(Error(rpc::UNKNOWN, _)) => "result_unknown",
            Err(_) => "error",
        };
        // Only catalog names may be audited. An unknown caller-supplied name
        // could contain arbitrary data and must not enter the ring.
        let known = self
            .catalog
            .lock()
            .expect("catalog lock")
            .routes
            .contains_key(name);
        self.record(
            agent,
            if known || result.is_ok() || matches!(result, Err(Error(rpc::UNKNOWN, _))) {
                name
            } else {
                ""
            },
            outcome,
        );
        result
    }

    async fn invoke(
        &self,
        name: &str,
        expected: Binding,
        arguments: Value,
        cancel: &CancellationToken,
        deadline: Instant,
    ) -> Result<Value, Error> {
        let route = self
            .catalog
            .lock()
            .expect("catalog lock")
            .routes
            .get(name)
            .cloned()
            .ok_or(rpc::STALE)?;
        // A different owner session or publication means the agent approved
        // a definition (or provider) other than the one now behind the name.
        if route.binding() != expected {
            return Err(rpc::STALE);
        }
        let s = &route.session;
        if route.revision != *s.revisions.borrow() {
            return Err(Error::busy());
        }
        if !policy::allowed(s.grant(), route.risk) {
            return Err(Error(-32001, "Tool not granted"));
        }
        if !schema::arguments(&route.definition["inputSchema"], &arguments) {
            return Err(Error::invalid());
        }
        let _global = self.calls.try_acquire().map_err(|_| Error::busy())?;
        let _provider = s.calls.try_acquire().map_err(|_| Error::busy())?;
        let _write = if route.risk != Risk::Read {
            let permit = s.writes.try_acquire().map_err(|_| Error::busy())?;
            if s.write_uncertain.load(Ordering::Acquire) {
                return Err(Error::busy());
            }
            Some(permit)
        } else {
            None
        };
        if !self
            .catalog
            .lock()
            .expect("catalog lock")
            .routes
            .get(name)
            .is_some_and(|current| Arc::ptr_eq(current, &route))
        {
            return Err(rpc::STALE);
        }
        if route.revision != *s.revisions.borrow() {
            return Err(Error::busy());
        }
        // The provider refuses to run unless its current definition still has
        // this digest, closing the race with a definition change in flight.
        let response = s
            .request(
                "tools/call",
                json!({"name":route.local_name,"arguments":arguments,"_meta":{(rpc::DEFINITION_DIGEST):route.digest}}),
                deadline,
                cancel,
            )
            .await;
        // A cooperative cancellation does not prove that a write has stopped.
        // Fence further writes on this session until it is re-authenticated.
        if route.risk != Risk::Read && matches!(response, Err(Error(rpc::UNKNOWN, _))) {
            s.write_uncertain.store(true, Ordering::Release);
        }
        let response = response?;
        if let Some(error) = response.get("error") {
            let error = Error(
                error["code"].as_i64().unwrap_or(-32603),
                "Provider returned an RPC error",
            );
            if error.0 == rpc::UNKNOWN && route.risk != Risk::Read {
                s.write_uncertain.store(true, Ordering::Release);
            }
            return Err(error);
        }
        let result = response["result"].clone();
        if !result["content"]
            .as_array()
            .is_some_and(|a| a.iter().all(valid_content))
            || result.get("isError").is_some_and(|v| !v.is_boolean())
            || result
                .get("structuredContent")
                .is_some_and(|v| !v.is_object())
            || (result["isError"] != true
                && route
                    .definition
                    .get("outputSchema")
                    .is_some_and(|schema| !schema::arguments(schema, &result["structuredContent"])))
        {
            return Err(Error::internal());
        }
        Ok(result)
    }
}

fn valid_content(content: &Value) -> bool {
    match content["type"].as_str() {
        Some("text") => content["text"].is_string(),
        Some("image" | "audio") => content["data"].is_string() && content["mimeType"].is_string(),
        Some("resource_link") => content["uri"].is_string() && content["name"].is_string(),
        Some("resource") => {
            let resource = &content["resource"];
            resource["uri"].is_string()
                && (resource["text"].is_string() ^ resource["blob"].is_string())
        }
        _ => false,
    }
}
