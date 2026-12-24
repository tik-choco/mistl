//! Consumer side of the AI network, ported from mistai's `consumer.ts` +
//! `client.ts` discovery behavior.
//!
//! ## Discovery
//!
//! Each room keeps a bounded catalog of provider hellos. The first eligible
//! chat provider is pinned for default requests; explicit raw model ids prefer
//! a provider advertising that id. Voice discovery selects the advertised
//! service without pinning a voice-only peer as the chat default.
//! `ai.trusted_providers` applies to the entire catalog, using the transport
//! sender's verified identity in this room. Disconnects remove the peer and
//! reject requests bound to that peer, leaving other providers' requests intact.
//!
//! ## Request lifecycle (mirrors consumer.ts)
//!
//! [`Consumer::request`] generates `id = protocol::random_id()`, registers
//! a pending entry, sends `llm_request` (include `model` only if `Some`),
//! then consumes events until done/error:
//!
//! - Chunks WITHOUT `seq` (legacy senders): apply immediately in arrival
//!   order (append delta to content, forward to `delta_tx`) -- no
//!   buffering.
//! - Chunks WITH `seq`: `seq < next_seq` -> drop (stale duplicate);
//!   `seq > next_seq` -> buffer in a map; `seq == next_seq` -> apply,
//!   `next_seq += 1`, then drain now-contiguous buffered entries.
//! - `llm_response_done`: final content = the message's `content` if
//!   `Some` (server copy wins), else the accumulated deltas. Resolve.
//! - `llm_error`: reject with the remote message (and, when present, the
//!   `code` -- e.g. `"unsupported_service"` -- appended for diagnosability;
//!   see `Event::Error`).
//! - Timeout is an INACTIVITY timeout: it resets on every received chunk,
//!   not a total deadline. On expiry, reject with a timeout error.
//!
//! Implementation shape: `handle_message` is synchronous (called from a
//! spawned dispatch task) and pushes events into the pending request's
//! `tokio::sync::mpsc` unbounded channel keyed by `id`; the `request()`
//! future owns reordering/accumulation and applies the inactivity timeout
//! as `tokio::time::timeout` around each channel `recv()`.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Result, bail};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};

use super::openai::{ChatOutput, ToolOptions};
use super::protocol::{self, ChatMessage, ProtocolMessage};
use super::{SendFn, ToolsUnsupported};
use crate::net::session::Sender;

/// The provider this consumer has locked onto.
#[derive(Debug, Clone)]
pub struct ProviderInfo {
    pub node_id: String,
    /// Models from the provider's latest `provider_hello` (may be empty).
    pub models: Vec<String>,
    /// Whether the latest hello included a model list (even an empty one).
    pub models_known: bool,
    /// Per-model metadata from the provider's latest hello.
    pub model_info: BTreeMap<String, protocol::ModelInfo>,
    /// Raw `services` from the provider's latest `provider_hello`, as
    /// decoded (`None` if the field was absent/invalid on the wire). This
    /// consumer only locks onto providers that advertise chat (see the
    /// module doc), so every `ProviderInfo` here is a chat provider by
    /// construction; `services` is kept as-received (not defaulted) so
    /// callers can distinguish an explicit `["chat"]` advertisement from a
    /// pre-`services` peer that omitted the field entirely.
    pub services: Option<Vec<String>>,
    /// Raw `voices` from the provider's latest `provider_hello`, as decoded
    /// (`None` if absent/invalid). This consumer never issues
    /// `tts_request`s itself (see the module doc's Discovery section, which
    /// only covers `llm_request`/chat) -- kept as-received purely so
    /// callers inspecting `ProviderInfo` (e.g. a status/dashboard surface)
    /// can see what the locked-in provider advertises, same as `services`.
    pub voices: Option<Vec<String>>,
    /// DID of the authenticated session the latest hello came in, if any.
    pub did: Option<String>,
    /// Whether the provider matched `ai.trusted_providers`. `false` when the
    /// allowlist is empty (legacy first-provider-wins pinning).
    pub trusted: bool,
}

/// Whether the verified `did` matches one `trusted` entry: a full did:key, or
/// a node id of the verified DID (16 hex, or `k1` and 32 hex). An unverified peer
/// (`did == None`) never matches.
fn provider_matches(trusted: &[String], did: Option<&str>) -> bool {
    let Some(did) = did else { return false };
    let node = crate::identity::node_id_for_did(did);
    trusted.iter().any(|t| {
        t == did || t.eq_ignore_ascii_case(&node) || crate::identity::did_has_node_id(did, t)
    })
}

/// Internal events routed to an in-flight [`Consumer::request`] call.
#[derive(Debug, Clone)]
enum Event {
    Chunk {
        delta: String,
        seq: Option<u64>,
    },
    Done {
        content: Option<String>,
        tool_calls: Option<serde_json::Value>,
    },
    /// `code` is the wire `llm_error.code` (e.g. `"unsupported_service"`),
    /// when present.
    Error {
        message: String,
        code: Option<String>,
    },
    Rejected {
        reason: String,
    },
}

/// Cap on accumulated response content per request.
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// Cap on out-of-order chunks held back waiting for a missing `seq`.
const MAX_BUFFERED_CHUNKS: usize = 1024;
/// Largest accepted distance between a chunk's `seq` and the next expected.
const MAX_SEQ_GAP: u64 = 1024;
/// Total wall-clock deadline per request, on top of the inactivity timeout.
const MAX_REQUEST_DURATION: Duration = Duration::from_secs(600);

/// Consumer state: provider lock + in-flight requests.
pub struct Consumer {
    send: SendFn,
    /// Request id -> (provider node id the request was sent to, event
    /// sink). Events whose sender differs from the recorded provider are
    /// dropped so another peer cannot inject into someone else's request.
    pending: Mutex<HashMap<String, (String, mpsc::UnboundedSender<Event>)>>,
    /// Locked-in provider, `None` until the first `provider_hello`.
    /// A `watch` channel lets `wait_for_provider` await lock-in without
    /// polling.
    provider: watch::Sender<Option<ProviderInfo>>,
    catalog: Mutex<BTreeMap<String, ProviderInfo>>,
    catalog_changed: tokio::sync::Notify,
    catalog_seen: std::sync::atomic::AtomicBool,
    /// `ai.trusted_providers`; empty = legacy first-wins (with a warning).
    trusted: Mutex<Vec<String>>,
}

impl Consumer {
    pub fn new(send: SendFn) -> std::sync::Arc<Self> {
        let (provider, _rx) = watch::channel(None);
        std::sync::Arc::new(Self {
            send,
            pending: Mutex::new(HashMap::new()),
            provider,
            catalog: Mutex::new(BTreeMap::new()),
            catalog_changed: tokio::sync::Notify::new(),
            catalog_seen: std::sync::atomic::AtomicBool::new(false),
            trusted: Mutex::new(Vec::new()),
        })
    }

    pub fn trusted_providers(&self) -> Vec<String> {
        self.trusted.lock().expect("trusted lock").clone()
    }

    /// Installs `ai.trusted_providers`. A currently pinned provider that no
    /// longer qualifies is dropped so a trusted one can take over.
    pub fn set_trusted_providers(&self, list: Vec<String>) {
        *self.trusted.lock().expect("trusted lock") = list.clone();
        self.catalog
            .lock()
            .expect("catalog lock")
            .retain(|_, info| list.is_empty() || provider_matches(&list, info.did.as_deref()));
        if list.is_empty() {
            return;
        }
        self.provider.send_if_modified(|current| {
            if current
                .as_ref()
                .is_some_and(|p| !provider_matches(&list, p.did.as_deref()))
            {
                *current = None;
                true
            } else {
                false
            }
        });
    }

    /// Feed one decoded inbound message. Only `provider_hello`,
    /// `llm_response_chunk`, `llm_response_done`, and `llm_error` are
    /// meaningful; everything else is ignored. On first `provider_hello`
    /// from a chat-capable provider (lock-in), reply `consumer_hello`
    /// directly to that provider via `self.send` (mistai does this to let
    /// the provider classify us). `provider_hello`s that don't advertise
    /// `"chat"` (see [`protocol::advertises_service`]) are not candidates
    /// at all -- see the module doc's "Discovery" section.
    /// Returns true when an accepted hello updates the bounded room catalog.
    pub fn handle_message(&self, from: impl Into<Sender>, msg: &ProtocolMessage) -> bool {
        let sender = from.into();
        let from = sender.node();
        match msg {
            ProtocolMessage::ProviderHello {
                model_info,
                models,
                services,
                voices,
            } => {
                if models.as_ref().is_some_and(|values| {
                    values.len() > 256 || values.iter().any(|v| v.len() > 512)
                }) || model_info.as_ref().is_some_and(|values| values.len() > 256)
                    || services.as_ref().is_some_and(|values| {
                        values.len() > 32 || values.iter().any(|v| v.len() > 128)
                    })
                    || voices.as_ref().is_some_and(|values| {
                        values.len() > 256 || values.iter().any(|v| v.len() > 256)
                    })
                {
                    return false;
                }
                let trusted_list = self.trusted.lock().expect("trusted lock").clone();
                let did = sender.authenticated().map(|peer| peer.did().to_owned());
                let trusted = provider_matches(&trusted_list, did.as_deref());
                if !trusted_list.is_empty() && !trusted {
                    debug!(
                        %from,
                        "ai: ignoring provider_hello from a peer not in ai.trusted_providers"
                    );
                    return false;
                }
                if services.as_ref().is_some_and(Vec::is_empty) {
                    self.catalog_seen
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    self.on_peer_disconnected(from);
                    return true;
                }
                {
                    let mut catalog = self.catalog.lock().expect("catalog lock");
                    if catalog.len() < 256 || catalog.contains_key(from) {
                        catalog.insert(
                            from.to_string(),
                            ProviderInfo {
                                did: did.clone(),
                                trusted,
                                node_id: from.to_string(),
                                models: models.clone().unwrap_or_default(),
                                models_known: models.is_some(),
                                model_info: model_info.clone().unwrap_or_default(),
                                services: services.clone(),
                                voices: voices.clone(),
                            },
                        );
                    } else {
                        return false;
                    }
                }
                self.catalog_seen
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                self.catalog_changed.notify_waiters();
                if !protocol::advertises_service(services, protocol::SERVICE_CHAT) {
                    self.provider.send_if_modified(|current| {
                        if current.as_ref().is_some_and(|p| p.node_id == from) {
                            *current = None;
                            true
                        } else {
                            false
                        }
                    });
                    return true;
                }
                let mut locked_in = false;
                self.provider.send_if_modified(|current| match current {
                    None => {
                        *current = Some(ProviderInfo {
                            did: did.clone(),
                            trusted,
                            node_id: from.to_string(),
                            models: models.clone().unwrap_or_default(),
                            models_known: models.is_some(),
                            model_info: model_info.clone().unwrap_or_default(),
                            services: services.clone(),
                            voices: voices.clone(),
                        });
                        locked_in = true;
                        true
                    }
                    Some(info) if info.node_id == from => {
                        info.models = models.clone().unwrap_or_default();
                        info.models_known = models.is_some();
                        info.model_info = model_info.clone().unwrap_or_default();
                        info.services = services.clone();
                        info.voices = voices.clone();
                        info.did = did.clone();
                        info.trusted = trusted;
                        true
                    }
                    Some(_) => false,
                });
                if locked_in {
                    if !trusted {
                        warn!(
                            %from,
                            did = ?did,
                            "ai: pinned an UNVERIFIED remote provider (first provider_hello wins); set ai.trusted_providers so strangers in the room cannot read prompts"
                        );
                    }
                    (self.send)(from, ProtocolMessage::ConsumerHello);
                }
                return true;
            }
            ProtocolMessage::LlmResponseChunk { id, delta, seq } => {
                self.send_event(
                    from,
                    id,
                    Event::Chunk {
                        delta: delta.clone(),
                        seq: *seq,
                    },
                );
            }
            ProtocolMessage::LlmResponseDone {
                id,
                content,
                tool_calls,
            } => {
                self.send_event(
                    from,
                    id,
                    Event::Done {
                        content: content.clone(),
                        tool_calls: tool_calls.clone(),
                    },
                );
            }
            ProtocolMessage::LlmError { id, message, code } => {
                self.send_event(
                    from,
                    id,
                    Event::Error {
                        message: message.clone(),
                        code: code.clone(),
                    },
                );
            }
            _ => {}
        }
        false
    }

    fn send_event(&self, from: &str, id: &str, event: Event) {
        let pending = self.pending.lock().expect("consumer pending lock");
        if let Some((provider, tx)) = pending.get(id) {
            if provider == from {
                let _ = tx.send(event);
            } else {
                debug!(%from, %id, "ai: dropping response event from a peer that is not the request's provider");
            }
        }
    }

    /// Reject only requests bound to the departing provider and clear its pin.
    pub fn on_peer_disconnected(&self, node_id: &str) {
        self.catalog.lock().expect("catalog lock").remove(node_id);
        self.catalog_changed.notify_waiters();
        self.provider.send_if_modified(|current| {
            if current.as_ref().map(|info| info.node_id.as_str()) == Some(node_id) {
                *current = None;
                true
            } else {
                false
            }
        });
        let pending = self.pending.lock().expect("consumer pending lock");
        for (_, tx) in pending.values().filter(|(peer, _)| peer == node_id) {
            let _ = tx.send(Event::Rejected {
                reason: "provider disconnected".into(),
            });
        }
    }

    /// The currently locked-in provider, if any.
    pub fn provider(&self) -> Option<ProviderInfo> {
        self.provider.borrow().clone()
    }

    pub fn models(&self) -> Vec<String> {
        let mut models = std::collections::BTreeSet::new();
        for info in self.catalog.lock().expect("catalog lock").values() {
            if protocol::advertises_service(&info.services, protocol::SERVICE_CHAT)
                || protocol::advertises_service(&info.services, protocol::SERVICE_OAI_CHAT)
                || protocol::advertises_service(&info.services, protocol::SERVICE_OAI_RESPONSES)
                || protocol::advertises_service(&info.services, protocol::SERVICE_OAI_COMPLETIONS)
                || protocol::advertises_service(&info.services, protocol::SERVICE_OAI_MULTIPART)
            {
                models.extend(info.models.iter().cloned());
            }
        }
        models.into_iter().collect()
    }

    /// Union of advertised metadata over the room catalog. Provider node-id
    /// order breaks kind conflicts; any metered advertisement wins.
    pub fn model_info(&self) -> BTreeMap<String, protocol::ModelInfo> {
        let mut merged: BTreeMap<String, protocol::ModelInfo> = BTreeMap::new();
        for provider in self.catalog.lock().expect("catalog lock").values() {
            for (model, info) in &provider.model_info {
                let entry = merged.entry(model.clone()).or_default();
                if entry.kind.is_none() {
                    entry.kind.clone_from(&info.kind);
                }
                entry.metered |= info.metered;
            }
        }
        merged
    }

    /// Reject unknown explicit local API models using current advertisements.
    /// No providers or only legacy hellos without model lists keep discovery.
    pub fn validate_api_model(&self, service: &str, model: Option<&str>) -> Result<()> {
        let Some(model) = model.filter(|m| !m.trim().is_empty() && *m != "network-auto") else {
            return Ok(());
        };
        let catalog = self.catalog.lock().expect("catalog lock");
        let available = || {
            catalog
                .values()
                .filter(|p| protocol::advertises_service(&p.services, service))
        };
        if available().any(|p| p.models.iter().any(|m| m == model)) {
            return Ok(());
        }
        if available().any(|p| p.models_known) {
            return Err(super::ModelNotFound {
                model: model.to_string(),
                offline: false,
            }
            .into());
        }
        Ok(())
    }

    pub async fn wait_for_catalog(&self, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, async {
            loop {
                let notified = self.catalog_changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.has_catalog() {
                    return;
                }
                notified.await;
            }
        })
        .await
        .is_ok()
    }

    pub fn has_catalog(&self) -> bool {
        self.catalog_seen.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn provider_for_model(&self, model: Option<&str>) -> Option<ProviderInfo> {
        let matches = |info: &ProviderInfo| {
            protocol::advertises_service(&info.services, protocol::SERVICE_CHAT)
                && model.is_none_or(|model| info.models.iter().any(|m| m == model))
        };
        self.provider()
            .filter(matches)
            .or_else(|| {
                self.catalog
                    .lock()
                    .expect("catalog lock")
                    .values()
                    .find(|info| matches(info))
                    .cloned()
            })
            .or_else(|| self.provider().filter(|info| info.models.is_empty()))
    }

    pub async fn wait_for_model(
        &self,
        model: Option<&str>,
        timeout: Duration,
    ) -> Result<ProviderInfo> {
        tokio::time::timeout(timeout, async {
            loop {
                let notified = self.catalog_changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(info) = self.provider_for_model(model) {
                    return info;
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("ai: no provider for the requested model found in the room"))
    }

    pub async fn wait_for_service(&self, service: &str, timeout: Duration) -> Result<ProviderInfo> {
        self.wait_for_service_model(service, None, timeout).await
    }

    /// Prefer a peer with transparent chat support over a compatible legacy
    /// peer. A legacy match returns None immediately (no failed upstream
    /// attempt or retry); the existing typed/vision path chooses that peer.
    pub async fn wait_for_chat_proxy(
        &self,
        model: Option<&str>,
        legacy_service: &str,
        local_available: bool,
        timeout: Duration,
    ) -> Result<Option<ProviderInfo>> {
        let endpoint = super::chat_proxy::Endpoint::current();
        if endpoint != super::chat_proxy::Endpoint::Chat {
            return Ok(self
                .wait_for_explicit_proxy(endpoint.service(), model, local_available, timeout)
                .await);
        }
        tokio::time::timeout(timeout, async {
            loop {
                let notified = self.catalog_changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                {
                    let catalog = self.catalog.lock().expect("catalog lock");
                    let modern = |p: &&ProviderInfo| {
                        protocol::advertises_service(&p.services, protocol::SERVICE_OAI_CHAT)
                    };
                    let legacy = |p: &&ProviderInfo| {
                        protocol::advertises_service(&p.services, legacy_service)
                    };
                    let matches =
                        |p: &&ProviderInfo| model.is_none_or(|m| p.models.iter().any(|id| id == m));
                    if let Some(info) = catalog.values().filter(modern).find(matches) {
                        return Ok(Some(info.clone()));
                    }
                    if local_available || catalog.values().filter(legacy).any(|p| matches(&p)) {
                        return Ok(None);
                    }
                    // A service with no advertised model lists retains the
                    // old discovery behavior; known lists take precedence.
                    let modern_known = catalog.values().filter(modern).any(|p| p.models_known);
                    let legacy_known = catalog.values().filter(legacy).any(|p| p.models_known);
                    if !modern_known {
                        if let Some(info) = catalog.values().filter(modern).next() {
                            return Ok(Some(info.clone()));
                        }
                    }
                    if !legacy_known && catalog.values().any(|p| legacy(&p)) {
                        return Ok(None);
                    }
                    if let Some(model) = model
                        && (modern_known || legacy_known)
                    {
                        return Err(super::ModelNotFound {
                            model: model.to_string(),
                            offline: false,
                        }
                        .into());
                    }
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("ai: no provider for the requested model found in the room"))?
    }

    /// Responses and legacy Completions have no typed fallback. Only a peer
    /// that explicitly offers the service can receive the request.
    async fn wait_for_explicit_proxy(
        &self,
        service: &str,
        model: Option<&str>,
        local_available: bool,
        timeout: Duration,
    ) -> Option<ProviderInfo> {
        tokio::time::timeout(timeout, async {
            loop {
                let notified = self.catalog_changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                {
                    let catalog = self.catalog.lock().expect("catalog lock");
                    let modern =
                        |p: &&ProviderInfo| protocol::advertises_service(&p.services, service);
                    let matches = |p: &&ProviderInfo| {
                        model.is_some_and(|m| p.models.iter().any(|id| id == m))
                    };
                    if let Some(info) = catalog.values().filter(modern).find(matches) {
                        return Some(info.clone());
                    }
                    if local_available {
                        return None;
                    }
                    // Unlike legacy chat, these endpoints require a model match;
                    // an unknown model list is not a reason to use a default.
                    if catalog.values().any(|p| matches(&p) || p.models_known) {
                        return None;
                    }
                }
                notified.await;
            }
        })
        .await
        .ok()
        .flatten()
    }

    /// Prefer raw multipart for a matching model. Only older routes with a
    /// defined JSON adapter may use the general OAI service instead.
    pub async fn wait_for_multipart_model(
        &self,
        model: &str,
        allow_legacy: bool,
        timeout: Duration,
    ) -> Result<ProviderInfo> {
        tokio::time::timeout(timeout, async {
            loop {
                let notified = self.catalog_changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                {
                    let catalog = self.catalog.lock().expect("catalog lock");
                    let modern = |p: &&ProviderInfo| {
                        protocol::advertises_service(&p.services, protocol::SERVICE_OAI_MULTIPART)
                    };
                    let legacy = |p: &&ProviderInfo| {
                        allow_legacy
                            && protocol::advertises_service(&p.services, protocol::SERVICE_OAI)
                    };
                    let matches = |p: &&ProviderInfo| p.models.iter().any(|id| id == model);
                    if let Some(info) = catalog
                        .values()
                        .filter(modern)
                        .find(matches)
                        .or_else(|| catalog.values().filter(legacy).find(matches))
                    {
                        return Ok(info.clone());
                    }
                    if catalog
                        .values()
                        .filter(|p| modern(p) || legacy(p))
                        .any(|p| p.models_known)
                    {
                        return Err(super::ModelNotFound {
                            model: model.to_string(),
                            offline: false,
                        }
                        .into());
                    }
                    // Unknown model lists retain the legacy discovery rule,
                    // but cannot take priority over an explicit model match.
                    if let Some(info) = catalog
                        .values()
                        .filter(modern)
                        .next()
                        .or_else(|| catalog.values().filter(legacy).next())
                    {
                        return Ok(info.clone());
                    }
                    if !allow_legacy && catalog.values().any(|p| matches(&p) || p.models_known) {
                        anyhow::bail!("ai: no multipart provider for the requested model");
                    }
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("ai: no multipart provider found in the room"))?
    }

    pub async fn wait_for_service_model(
        &self,
        service: &str,
        model: Option<&str>,
        timeout: Duration,
    ) -> Result<ProviderInfo> {
        tokio::time::timeout(timeout, async {
            loop {
                let notified = self.catalog_changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let info = self
                    .catalog
                    .lock()
                    .expect("catalog lock")
                    .values()
                    .find(|p| {
                        protocol::advertises_service(&p.services, service)
                            && model.is_none_or(|m| {
                                p.models.is_empty() || p.models.iter().any(|id| id == m)
                            })
                    })
                    .cloned();
                if let Some(info) = info {
                    return info;
                }
                notified.await;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("ai: no {service} provider found in the room"))
    }

    /// Wait until a provider is locked in (or `timeout` elapses -> error
    /// "no provider found"). Returns immediately when already locked.
    #[cfg(test)]
    pub async fn wait_for_provider(&self, timeout: Duration) -> Result<ProviderInfo> {
        let mut rx = self.provider.subscribe();
        let wait = async {
            loop {
                if let Some(info) = rx.borrow().clone() {
                    return info;
                }
                if rx.changed().await.is_err() {
                    // Sender dropped; Consumer is gone. Park forever so the
                    // outer timeout fires instead of returning a bogus value.
                    std::future::pending::<()>().await;
                }
            }
        };
        tokio::time::timeout(timeout, wait)
            .await
            .map_err(|_| anyhow::anyhow!("no provider found"))
    }

    /// Run one chat request against `provider_id` per the module doc.
    /// `inactivity_timeout` resets on every chunk.
    /// Text-only convenience over [`Consumer::request_tools`] (test helper).
    #[cfg(test)]
    pub async fn request(
        &self,
        provider_id: &str,
        messages: Vec<ChatMessage>,
        model: Option<String>,
        inactivity_timeout: Duration,
        delta_tx: Option<UnboundedSender<String>>,
    ) -> Result<String> {
        Ok(self
            .request_tools(
                provider_id,
                messages,
                ToolOptions::default(),
                model,
                inactivity_timeout,
                delta_tx,
            )
            .await?
            .content)
    }

    /// [`Consumer::request`] with the optional tool-calling fields. When the
    /// request uses any tool field (`tools`/`tool_choice`, or messages with
    /// the `tool` role / `tool_calls` / `tool_call_id`) the provider must
    /// currently advertise `"tools"`; otherwise this fails with
    /// [`ToolsUnsupported`] **before anything is sent**, so peers that
    /// predate the extension never see the new fields.
    pub async fn request_tools(
        &self,
        provider_id: &str,
        messages: Vec<ChatMessage>,
        tools: ToolOptions,
        model: Option<String>,
        inactivity_timeout: Duration,
        delta_tx: Option<UnboundedSender<String>>,
    ) -> Result<ChatOutput> {
        if tools.request_uses_tools(&messages) {
            let supported = self
                .catalog
                .lock()
                .expect("catalog lock")
                .get(provider_id)
                .is_some_and(|info| {
                    protocol::advertises_service(&info.services, protocol::SERVICE_TOOLS)
                });
            if !supported {
                return Err(anyhow::Error::new(ToolsUnsupported));
            }
        }
        let ToolOptions {
            tools,
            tool_choice,
            reasoning_effort,
        } = tools;
        let id = protocol::random_id();
        let (tx, mut rx) = mpsc::unbounded_channel::<Event>();
        self.pending
            .lock()
            .expect("consumer pending lock")
            .insert(id.clone(), (provider_id.to_string(), tx));

        // Always remove the pending entry on every exit path.
        struct RemoveOnDrop<'a> {
            consumer: &'a Consumer,
            id: &'a str,
        }
        impl Drop for RemoveOnDrop<'_> {
            fn drop(&mut self) {
                self.consumer
                    .pending
                    .lock()
                    .expect("consumer pending lock")
                    .remove(self.id);
            }
        }
        let _guard = RemoveOnDrop {
            consumer: self,
            id: &id,
        };

        (self.send)(
            provider_id,
            ProtocolMessage::LlmRequest {
                id: id.clone(),
                messages,
                model,
                reasoning_effort,
                tools,
                tool_choice,
            },
        );

        let mut content = String::new();
        let mut next_seq: u64 = 0;
        let mut buffered: BTreeMap<u64, String> = BTreeMap::new();
        let deadline = tokio::time::Instant::now() + MAX_REQUEST_DURATION;

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                bail!("request timed out");
            }
            let wait = inactivity_timeout.min(remaining);
            let event = match tokio::time::timeout(wait, rx.recv()).await {
                Ok(Some(event)) => event,
                Ok(None) => bail!("request channel closed unexpectedly"),
                Err(_) => bail!("request timed out"),
            };

            match event {
                Event::Chunk { delta, seq } => match seq {
                    None => {
                        if content.len() + delta.len() > MAX_RESPONSE_BYTES {
                            bail!("provider response exceeded the maximum size");
                        }
                        content.push_str(&delta);
                        if let Some(tx) = &delta_tx {
                            let _ = tx.send(delta);
                        }
                    }
                    Some(seq) if seq < next_seq => {
                        // Stale duplicate; drop.
                    }
                    Some(seq) if seq > next_seq => {
                        if seq - next_seq > MAX_SEQ_GAP
                            || (buffered.len() >= MAX_BUFFERED_CHUNKS
                                && !buffered.contains_key(&seq))
                        {
                            bail!("provider sent too many out-of-order chunks");
                        }
                        buffered.insert(seq, delta);
                        let buffered_bytes: usize = buffered.values().map(String::len).sum();
                        if content.len() + buffered_bytes > MAX_RESPONSE_BYTES {
                            bail!("provider response exceeded the maximum size");
                        }
                    }
                    Some(_) => {
                        if content.len() + delta.len() > MAX_RESPONSE_BYTES {
                            bail!("provider response exceeded the maximum size");
                        }
                        content.push_str(&delta);
                        if let Some(tx) = &delta_tx {
                            let _ = tx.send(delta);
                        }
                        next_seq += 1;
                        while let Some(next) = buffered.remove(&next_seq) {
                            if content.len() + next.len() > MAX_RESPONSE_BYTES {
                                bail!("provider response exceeded the maximum size");
                            }
                            content.push_str(&next);
                            if let Some(tx) = &delta_tx {
                                let _ = tx.send(next);
                            }
                            next_seq += 1;
                        }
                    }
                },
                Event::Done {
                    content: final_content,
                    tool_calls,
                } => {
                    if let Some(calls) = &tool_calls {
                        let too_many = calls
                            .as_array()
                            .is_none_or(|a| a.len() > protocol::MAX_TOOL_CALLS);
                        if too_many || calls.to_string().len() > MAX_RESPONSE_BYTES {
                            bail!("provider response exceeded the maximum size");
                        }
                    }
                    // An empty array means "no calls".
                    let tool_calls =
                        tool_calls.filter(|c| c.as_array().is_some_and(|a| !a.is_empty()));
                    if let Some(final_content) = final_content {
                        if final_content.len() > MAX_RESPONSE_BYTES {
                            bail!("provider response exceeded the maximum size");
                        }
                        return Ok(ChatOutput {
                            content: final_content,
                            tool_calls,
                        });
                    }
                    return Ok(ChatOutput {
                        content,
                        tool_calls,
                    });
                }
                Event::Error { message, code } => {
                    // `code` (e.g. "unsupported_service") is appended for
                    // diagnosability -- this consumer doesn't act on it
                    // (no automatic failover; see the module doc), it just
                    // surfaces it to the caller/logs.
                    match code {
                        Some(code) => bail!("{message} (code: {code})"),
                        None => bail!(message),
                    }
                }
                Event::Rejected { reason } => {
                    bail!(reason);
                }
            }
        }
    }

    /// Reject every in-flight request with `reason`.
    pub fn reject_all(&self, reason: &str) {
        let senders: Vec<_> = {
            let pending = self.pending.lock().expect("consumer pending lock");
            pending.values().map(|(_, tx)| tx.clone()).collect()
        };
        for tx in senders {
            let _ = tx.send(Event::Rejected {
                reason: reason.to_string(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::time::sleep;

    #[tokio::test]
    async fn raw_chat_discovery_uses_both_service_catalogs() {
        let consumer = Consumer::new(Arc::new(|_, _| {}));
        for (peer, service, model) in [
            ("legacy", protocol::SERVICE_CHAT, "legacy-model"),
            ("modern", protocol::SERVICE_OAI_CHAT, "chat-model"),
        ] {
            consumer.handle_message(
                peer,
                &ProtocolMessage::ProviderHello {
                    model_info: None,
                    models: Some(vec![model.into()]),
                    services: Some(vec![service.into()]),
                    voices: None,
                },
            );
        }
        assert_eq!(consumer.models(), vec!["chat-model", "legacy-model"]);
        let timeout = Duration::from_millis(100);
        let modern = consumer
            .wait_for_chat_proxy(Some("chat-model"), protocol::SERVICE_CHAT, false, timeout)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(modern.node_id, "modern");
        assert!(
            consumer
                .wait_for_chat_proxy(Some("legacy-model"), protocol::SERVICE_CHAT, false, timeout,)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            consumer
                .wait_for_chat_proxy(
                    Some("missing-model"),
                    protocol::SERVICE_CHAT,
                    false,
                    timeout,
                )
                .await
                .unwrap_err()
                .downcast_ref::<super::super::ModelNotFound>()
                .is_some()
        );
    }

    #[tokio::test]
    async fn request_sends_effort_without_requiring_tools() {
        let (consumer, sent) = locked(Some(vec!["chat".into()]));
        let c = consumer.clone();
        let task = tokio::spawn(async move {
            c.request_tools(
                "provider1",
                vec![chat("hi")],
                ToolOptions {
                    reasoning_effort: Some("none".into()),
                    ..Default::default()
                },
                None,
                Duration::from_secs(1),
                None,
            )
            .await
        });
        let id = loop {
            if let Some((
                _,
                ProtocolMessage::LlmRequest {
                    id,
                    reasoning_effort,
                    ..
                },
            )) = sent.lock().unwrap().first()
            {
                assert_eq!(reasoning_effort.as_deref(), Some("none"));
                break id.clone();
            }
            tokio::task::yield_now().await;
        };
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseDone {
                id,
                content: Some("ok".into()),
                tool_calls: None,
            },
        );
        assert_eq!(task.await.unwrap().unwrap().content, "ok");
    }

    #[tokio::test]
    async fn api_model_validation_preserves_no_provider_and_legacy_discovery() {
        let consumer = Consumer::new(Arc::new(|_, _| {}));
        consumer
            .validate_api_model(protocol::SERVICE_CHAT, Some("unknown"))
            .unwrap();
        let error = consumer
            .wait_for_model(Some("unknown"), Duration::from_millis(1))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no provider"));
        assert!(
            error
                .downcast_ref::<super::super::ModelNotFound>()
                .is_none()
        );
        consumer.handle_message(
            "legacy",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: None,
                services: None,
                voices: None,
            },
        );
        consumer
            .validate_api_model(protocol::SERVICE_CHAT, Some("unknown"))
            .unwrap();
        assert_eq!(
            consumer
                .provider_for_model(Some("unknown"))
                .unwrap()
                .node_id,
            "legacy"
        );
    }

    #[test]
    fn api_model_validation_uses_live_lists_including_empty_lists() {
        let consumer = Consumer::new(Arc::new(|_, _| {}));
        for (peer, models) in [("one", vec!["a".into()]), ("two", vec!["b".into()])] {
            consumer.handle_message(
                peer,
                &ProtocolMessage::ProviderHello {
                    model_info: None,
                    models: Some(models),
                    services: Some(vec!["chat".into()]),
                    voices: None,
                },
            );
        }
        for model in [None, Some(""), Some("network-auto"), Some("a"), Some("b")] {
            consumer
                .validate_api_model(protocol::SERVICE_CHAT, model)
                .unwrap();
        }
        assert!(
            consumer
                .validate_api_model(protocol::SERVICE_CHAT, Some("missing"))
                .unwrap_err()
                .downcast_ref::<super::super::ModelNotFound>()
                .is_some()
        );
        consumer.on_peer_disconnected("one");
        assert!(
            consumer
                .validate_api_model(protocol::SERVICE_CHAT, Some("a"))
                .is_err()
        );
        consumer.handle_message(
            "two",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: Some(vec![]),
                services: Some(vec!["tts".into()]),
                voices: None,
            },
        );
        assert!(
            consumer
                .validate_api_model(protocol::SERVICE_TTS, Some("b"))
                .is_err()
        );
        // A known voice-only provider preserves the "no chat provider" path.
        consumer
            .validate_api_model(protocol::SERVICE_CHAT, Some("missing"))
            .unwrap();
        consumer.handle_message(
            "two",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: None,
                services: Some(vec!["tts".into()]),
                voices: None,
            },
        );
        consumer
            .validate_api_model(protocol::SERVICE_TTS, Some("b"))
            .unwrap();
        consumer.on_peer_disconnected("two");
        consumer
            .validate_api_model(protocol::SERVICE_CHAT, Some("missing"))
            .unwrap();
    }

    #[test]
    fn room_catalog_unions_raw_models_and_prefers_an_explicit_match() {
        let consumer = Consumer::new(Arc::new(|_, _| {}));
        for (peer, models) in [
            ("first", vec![]),
            ("second", vec!["raw".into(), "other".into()]),
        ] {
            consumer.handle_message(
                peer,
                &ProtocolMessage::ProviderHello {
                    model_info: None,
                    models: Some(models),
                    services: Some(vec!["chat".into()]),
                    voices: None,
                },
            );
        }
        assert_eq!(consumer.models(), vec!["other", "raw"]);
        assert_eq!(
            consumer.provider_for_model(Some("raw")).unwrap().node_id,
            "second"
        );
        consumer.handle_message(
            "second",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: Some(vec![]),
                services: Some(vec![]),
                voices: None,
            },
        );
        assert!(consumer.models().is_empty());
    }

    #[test]
    fn room_catalog_merges_model_info_and_refreshes_it() {
        let consumer = Consumer::new(Arc::new(|_, _| {}));
        let info = |kind: Option<&str>, metered| protocol::ModelInfo {
            kind: kind.map(String::from),
            metered,
        };
        let first = BTreeMap::from([
            ("video-model".into(), info(None, true)),
            ("image-model".into(), info(Some("image"), false)),
        ]);
        let second = BTreeMap::from([
            ("video-model".into(), info(Some("video"), false)),
            ("image-model".into(), info(Some("other"), true)),
            ("music-model".into(), info(Some("music"), false)),
        ]);
        for (peer, metadata) in [("first", &first), ("second", &second)] {
            assert!(consumer.handle_message(
                peer,
                &ProtocolMessage::ProviderHello {
                    models: Some(metadata.keys().cloned().collect()),
                    services: Some(vec!["chat".into()]),
                    voices: None,
                    model_info: Some(metadata.clone()),
                }
            ));
        }
        assert_eq!(consumer.provider().unwrap().model_info, first);
        assert_eq!(
            consumer.model_info(),
            BTreeMap::from([
                ("video-model".into(), info(Some("video"), true)),
                ("image-model".into(), info(Some("image"), true)),
                ("music-model".into(), info(Some("music"), false)),
            ])
        );
        assert!(consumer.handle_message(
            "first",
            &ProtocolMessage::ProviderHello {
                models: Some(vec!["video-model".into(), "image-model".into()]),
                services: Some(vec!["chat".into()]),
                voices: None,
                model_info: None,
            }
        ));
        assert!(consumer.provider().unwrap().model_info.is_empty());
        assert_eq!(consumer.model_info(), second);
        consumer.on_peer_disconnected("second");
        assert!(consumer.model_info().is_empty());
    }

    #[test]
    fn room_catalog_rejects_oversized_model_info() {
        let consumer = Consumer::new(Arc::new(|_, _| {}));
        let mut metadata: BTreeMap<_, _> = (0..256)
            .map(|i| (format!("model-{i}"), protocol::ModelInfo::default()))
            .collect();
        let hello =
            |metadata: BTreeMap<String, protocol::ModelInfo>| ProtocolMessage::ProviderHello {
                models: None,
                services: None,
                voices: None,
                model_info: Some(metadata),
            };
        assert!(consumer.handle_message("first", &hello(metadata.clone())));
        metadata.insert("extra-model".into(), protocol::ModelInfo::default());
        let oversized = protocol::decode(&protocol::encode(&hello(metadata))).unwrap();
        assert!(!consumer.handle_message("first", &oversized));
        assert_eq!(consumer.model_info().len(), 256);
        assert_eq!(consumer.provider().unwrap().model_info.len(), 256);
    }

    #[tokio::test]
    async fn voice_only_peers_are_discovered_without_becoming_chat_providers() {
        let consumer = Consumer::new(Arc::new(|_, _| {}));
        consumer.handle_message(
            "voice",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: None,
                services: Some(vec!["tts".into()]),
                voices: None,
            },
        );
        assert!(consumer.provider().is_none());
        assert_eq!(
            consumer
                .wait_for_service("tts", Duration::from_millis(10))
                .await
                .unwrap()
                .node_id,
            "voice"
        );
        consumer.on_peer_disconnected("voice");
        assert!(
            consumer
                .wait_for_service("tts", Duration::from_millis(1))
                .await
                .is_err()
        );
    }

    #[test]
    fn disconnect_rejects_only_requests_for_that_catalog_provider() {
        let consumer = Consumer::new(Arc::new(|_, _| {}));
        let (first_tx, mut first_rx) = mpsc::unbounded_channel();
        let (second_tx, mut second_rx) = mpsc::unbounded_channel();
        consumer
            .pending
            .lock()
            .unwrap()
            .insert("one".into(), ("first".into(), first_tx));
        consumer
            .pending
            .lock()
            .unwrap()
            .insert("two".into(), ("second".into(), second_tx));
        consumer.on_peer_disconnected("second");
        assert!(first_rx.try_recv().is_err());
        assert!(matches!(second_rx.try_recv(), Ok(Event::Rejected { .. })));
    }

    #[tokio::test]
    async fn tools_work_with_a_model_provider_that_is_not_the_default_pin() {
        let (consumer, sent) = locked(Some(vec!["chat".into()]));
        consumer.handle_message(
            "second",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: Some(vec!["raw".into()]),
                services: Some(vec!["chat".into(), "tools".into()]),
                voices: None,
            },
        );
        let task = {
            let consumer = consumer.clone();
            tokio::spawn(async move {
                consumer
                    .request_tools(
                        "second",
                        vec![chat("hi")],
                        tool_opts(),
                        Some("raw".into()),
                        Duration::from_millis(500),
                        None,
                    )
                    .await
            })
        };
        sleep(Duration::from_millis(20)).await;
        let id = last_request_id(&sent);
        consumer.handle_message(
            "second",
            &ProtocolMessage::LlmResponseDone {
                id,
                content: Some("ok".into()),
                tool_calls: None,
            },
        );
        assert_eq!(task.await.unwrap().unwrap().content, "ok");
    }

    type Sent = Arc<Mutex<Vec<(String, ProtocolMessage)>>>;

    fn fake_send() -> (SendFn, Sent) {
        let sent: Sent = Arc::new(Mutex::new(Vec::new()));
        let sent2 = sent.clone();
        let send: SendFn = Arc::new(move |to: &str, msg: ProtocolMessage| {
            sent2.lock().unwrap().push((to.to_string(), msg));
        });
        (send, sent)
    }

    fn last_request_id(sent: &Sent) -> String {
        let sent = sent.lock().unwrap();
        for (_, msg) in sent.iter().rev() {
            if let ProtocolMessage::LlmRequest { id, .. } = msg {
                return id.clone();
            }
        }
        panic!("no llm_request found in sent messages");
    }

    fn chat(content: &str) -> ChatMessage {
        ChatMessage {
            tool_calls: None,
            tool_call_id: None,
            role: "user".into(),
            content: content.into(),
        }
    }

    #[tokio::test]
    async fn seq_reorder_delivers_in_order() {
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);
        let c2 = consumer.clone();
        let (delta_tx, mut delta_rx) = mpsc::unbounded_channel();
        let handle = tokio::spawn(async move {
            c2.request(
                "provider1",
                vec![chat("hi")],
                None,
                Duration::from_millis(500),
                Some(delta_tx),
            )
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let id = last_request_id(&sent);

        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseChunk {
                id: id.clone(),
                delta: "b".into(),
                seq: Some(1),
            },
        );
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseChunk {
                id: id.clone(),
                delta: "a".into(),
                seq: Some(0),
            },
        );
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseChunk {
                id: id.clone(),
                delta: "c".into(),
                seq: Some(2),
            },
        );
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseDone {
                tool_calls: None,
                id: id.clone(),
                content: None,
            },
        );

        let result = handle.await.unwrap().unwrap();
        assert_eq!(result, "abc");

        let mut deltas = Vec::new();
        while let Ok(d) = delta_rx.try_recv() {
            deltas.push(d);
        }
        assert_eq!(deltas, vec!["a", "b", "c"]);
    }

    #[tokio::test]
    async fn stale_duplicate_is_dropped() {
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);
        let c2 = consumer.clone();
        let handle = tokio::spawn(async move {
            c2.request(
                "provider1",
                vec![chat("hi")],
                None,
                Duration::from_millis(500),
                None,
            )
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let id = last_request_id(&sent);

        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseChunk {
                id: id.clone(),
                delta: "a".into(),
                seq: Some(0),
            },
        );
        // Stale duplicate of seq 0, should be dropped.
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseChunk {
                id: id.clone(),
                delta: "X".into(),
                seq: Some(0),
            },
        );
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseChunk {
                id: id.clone(),
                delta: "b".into(),
                seq: Some(1),
            },
        );
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseDone {
                tool_calls: None,
                id: id.clone(),
                content: None,
            },
        );

        let result = handle.await.unwrap().unwrap();
        assert_eq!(result, "ab");
    }

    #[tokio::test]
    async fn legacy_no_seq_arrival_order() {
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);
        let c2 = consumer.clone();
        let handle = tokio::spawn(async move {
            c2.request(
                "provider1",
                vec![chat("hi")],
                None,
                Duration::from_millis(500),
                None,
            )
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let id = last_request_id(&sent);

        for d in ["a", "b", "c"] {
            consumer.handle_message(
                "provider1",
                &ProtocolMessage::LlmResponseChunk {
                    id: id.clone(),
                    delta: d.into(),
                    seq: None,
                },
            );
        }
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseDone {
                tool_calls: None,
                id: id.clone(),
                content: None,
            },
        );

        let result = handle.await.unwrap().unwrap();
        assert_eq!(result, "abc");
    }

    #[tokio::test]
    async fn done_content_overrides_accumulated() {
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);
        let c2 = consumer.clone();
        let handle = tokio::spawn(async move {
            c2.request(
                "provider1",
                vec![chat("hi")],
                None,
                Duration::from_millis(500),
                None,
            )
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let id = last_request_id(&sent);

        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseChunk {
                id: id.clone(),
                delta: "partial".into(),
                seq: Some(0),
            },
        );
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseDone {
                tool_calls: None,
                id: id.clone(),
                content: Some("server copy wins".into()),
            },
        );

        let result = handle.await.unwrap().unwrap();
        assert_eq!(result, "server copy wins");
    }

    #[tokio::test]
    async fn done_falls_back_to_accumulated_when_no_content() {
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);
        let c2 = consumer.clone();
        let handle = tokio::spawn(async move {
            c2.request(
                "provider1",
                vec![chat("hi")],
                None,
                Duration::from_millis(500),
                None,
            )
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let id = last_request_id(&sent);

        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseChunk {
                id: id.clone(),
                delta: "accumulated".into(),
                seq: Some(0),
            },
        );
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseDone {
                tool_calls: None,
                id: id.clone(),
                content: None,
            },
        );

        let result = handle.await.unwrap().unwrap();
        assert_eq!(result, "accumulated");
    }

    #[tokio::test]
    async fn inactivity_timeout_fires_with_no_activity() {
        let (send, _sent) = fake_send();
        let consumer = Consumer::new(send);
        let result = consumer
            .request(
                "provider1",
                vec![chat("hi")],
                None,
                Duration::from_millis(60),
                None,
            )
            .await;
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("timed out"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn inactivity_timeout_resets_on_chunk_activity() {
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);
        let c2 = consumer.clone();
        let handle = tokio::spawn(async move {
            c2.request(
                "provider1",
                vec![chat("hi")],
                None,
                Duration::from_millis(150),
                None,
            )
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let id = last_request_id(&sent);

        // Each gap is well under the 150ms inactivity timeout, so chunk
        // activity should keep resetting the timer.
        sleep(Duration::from_millis(60)).await;
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseChunk {
                id: id.clone(),
                delta: "a".into(),
                seq: Some(0),
            },
        );
        sleep(Duration::from_millis(60)).await;
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseChunk {
                id: id.clone(),
                delta: "b".into(),
                seq: Some(1),
            },
        );
        sleep(Duration::from_millis(60)).await;
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseDone {
                tool_calls: None,
                id: id.clone(),
                content: None,
            },
        );

        let result = handle.await.unwrap().unwrap();
        assert_eq!(result, "ab");
    }

    #[tokio::test]
    async fn inactivity_timeout_fires_despite_earlier_activity() {
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);
        let c2 = consumer.clone();
        let handle = tokio::spawn(async move {
            c2.request(
                "provider1",
                vec![chat("hi")],
                None,
                Duration::from_millis(100),
                None,
            )
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let id = last_request_id(&sent);

        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseChunk {
                id: id.clone(),
                delta: "a".into(),
                seq: Some(0),
            },
        );
        // No further activity for longer than the inactivity timeout.
        let result = handle.await.unwrap();
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("timed out"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn llm_error_rejects_request() {
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);
        let c2 = consumer.clone();
        let handle = tokio::spawn(async move {
            c2.request(
                "provider1",
                vec![chat("hi")],
                None,
                Duration::from_millis(500),
                None,
            )
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let id = last_request_id(&sent);

        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmError {
                id: id.clone(),
                message: "upstream exploded".into(),
                code: None,
            },
        );

        let err = handle.await.unwrap().unwrap_err();
        assert_eq!(err.to_string(), "upstream exploded");
    }

    #[tokio::test]
    async fn llm_error_with_code_appends_code_to_error_message() {
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);
        let c2 = consumer.clone();
        let handle = tokio::spawn(async move {
            c2.request(
                "provider1",
                vec![chat("hi")],
                None,
                Duration::from_millis(500),
                None,
            )
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let id = last_request_id(&sent);

        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmError {
                id: id.clone(),
                message: "chat not supported".into(),
                code: Some("unsupported_service".into()),
            },
        );

        let err = handle.await.unwrap().unwrap_err();
        assert_eq!(
            err.to_string(),
            "chat not supported (code: unsupported_service)"
        );
    }

    #[tokio::test]
    async fn reject_all_rejects_every_pending_request() {
        let (send, _sent) = fake_send();
        let consumer = Consumer::new(send);
        let c2 = consumer.clone();
        let c3 = consumer.clone();
        let h1 = tokio::spawn(async move {
            c2.request(
                "provider1",
                vec![chat("hi")],
                None,
                Duration::from_secs(5),
                None,
            )
            .await
        });
        let h2 = tokio::spawn(async move {
            c3.request(
                "provider1",
                vec![chat("yo")],
                None,
                Duration::from_secs(5),
                None,
            )
            .await
        });
        sleep(Duration::from_millis(20)).await;
        assert_eq!(consumer.pending.lock().unwrap().len(), 2);

        consumer.reject_all("shutting down");

        let e1 = h1.await.unwrap().unwrap_err();
        let e2 = h2.await.unwrap().unwrap_err();
        assert_eq!(e1.to_string(), "shutting down");
        assert_eq!(e2.to_string(), "shutting down");
        assert_eq!(consumer.pending.lock().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn provider_lock_in_first_wins_and_replies_consumer_hello() {
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);

        consumer.handle_message(
            "p1",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: Some(vec!["chat-model".into()]),
                services: None,
                voices: None,
            },
        );

        let info = consumer.provider().expect("should be locked in");
        assert_eq!(info.node_id, "p1");
        assert_eq!(info.models, vec!["chat-model".to_string()]);

        let sent = sent.lock().unwrap();
        assert!(
            sent.iter()
                .any(|(to, msg)| to == "p1" && matches!(msg, ProtocolMessage::ConsumerHello)),
            "expected a consumer_hello reply to p1, got: {sent:?}"
        );
    }

    #[tokio::test]
    async fn provider_lock_in_same_id_refreshes_models() {
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);

        consumer.handle_message(
            "p1",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: Some(vec!["chat-model".into()]),
                services: None,
                voices: None,
            },
        );
        consumer.handle_message(
            "p1",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: Some(vec!["chat-model".into(), "chat-model-mini".into()]),
                services: None,
                voices: None,
            },
        );

        let info = consumer.provider().unwrap();
        assert_eq!(info.node_id, "p1");
        assert_eq!(
            info.models,
            vec!["chat-model".to_string(), "chat-model-mini".to_string()]
        );

        // Only the first hello should have triggered a consumer_hello reply.
        let consumer_hellos = sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(to, msg)| to == "p1" && matches!(msg, ProtocolMessage::ConsumerHello))
            .count();
        assert_eq!(consumer_hellos, 1);
    }

    #[tokio::test]
    async fn provider_lock_in_stores_services() {
        let (send, _sent) = fake_send();
        let consumer = Consumer::new(send);

        consumer.handle_message(
            "p1",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: Some(vec!["chat-model".into()]),
                services: Some(vec!["chat".into(), "tts".into()]),
                voices: Some(vec!["alloy".into()]),
            },
        );

        let info = consumer.provider().expect("should be locked in");
        assert_eq!(
            info.services,
            Some(vec!["chat".to_string(), "tts".to_string()])
        );
        assert_eq!(info.voices, Some(vec!["alloy".to_string()]));
    }

    #[tokio::test]
    async fn provider_hello_without_chat_service_is_not_a_lock_in_candidate() {
        // A voice/embedding-only provider (services present, but no
        // "chat") must not be locked onto: this consumer only issues
        // llm_request/chat, so it must keep waiting for a chat-capable
        // provider instead.
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);

        consumer.handle_message(
            "voice-only",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: None,
                services: Some(vec!["tts".into(), "stt".into()]),
                voices: None,
            },
        );

        assert!(
            consumer.provider().is_none(),
            "must not lock onto a non-chat provider"
        );
        let sent_to_voice_only = sent
            .lock()
            .unwrap()
            .iter()
            .any(|(to, _)| to == "voice-only");
        assert!(
            !sent_to_voice_only,
            "must not reply consumer_hello to a non-chat provider"
        );
    }

    #[tokio::test]
    async fn chat_provider_hello_after_non_chat_hello_still_locks_in() {
        // A non-chat hello arriving first must not "use up" the first-wins
        // slot -- the first genuinely chat-capable hello should still win.
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);

        consumer.handle_message(
            "voice-only",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: None,
                services: Some(vec!["tts".into()]),
                voices: None,
            },
        );
        consumer.handle_message(
            "chat-provider",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: Some(vec!["chat-model".into()]),
                services: Some(vec!["chat".into()]),
                voices: None,
            },
        );

        let info = consumer.provider().expect("should be locked in");
        assert_eq!(info.node_id, "chat-provider");
        let sent = sent.lock().unwrap();
        assert!(
            sent.iter()
                .any(|(to, msg)| to == "chat-provider"
                    && matches!(msg, ProtocolMessage::ConsumerHello)),
            "expected a consumer_hello reply to the chat provider, got: {sent:?}"
        );
    }

    #[tokio::test]
    async fn provider_hello_missing_services_defaults_to_chat_and_locks_in() {
        // The wire spec's backward-compat default: a `provider_hello` with
        // no `services` field at all (pre-services-extension peer, e.g.
        // tc-mistllm core / older mistl) is treated as chat-only, so it
        // must still be a valid lock-in candidate.
        let (send, _sent) = fake_send();
        let consumer = Consumer::new(send);

        consumer.handle_message(
            "legacy-provider",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: None,
                services: None,
                voices: None,
            },
        );

        let info = consumer.provider().expect("should be locked in");
        assert_eq!(info.node_id, "legacy-provider");
    }

    #[tokio::test]
    async fn provider_lock_in_ignores_other_ids() {
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);

        consumer.handle_message(
            "p1",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: None,
                services: None,
                voices: None,
            },
        );
        consumer.handle_message(
            "p2",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: Some(vec!["other-model".into()]),
                services: None,
                voices: None,
            },
        );

        let info = consumer.provider().unwrap();
        assert_eq!(info.node_id, "p1");

        let sent_to_p2 = sent.lock().unwrap().iter().any(|(to, _)| to == "p2");
        assert!(!sent_to_p2, "should not reply to a non-locked-in provider");
    }

    #[tokio::test]
    async fn disconnect_of_locked_provider_clears_lock_and_rejects_pending() {
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);
        consumer.handle_message(
            "p1",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: None,
                services: None,
                voices: None,
            },
        );
        assert!(consumer.provider().is_some());

        let c2 = consumer.clone();
        let handle = tokio::spawn(async move {
            c2.request("p1", vec![chat("hi")], None, Duration::from_secs(5), None)
                .await
        });
        sleep(Duration::from_millis(20)).await;
        let _ = last_request_id(&sent);

        consumer.on_peer_disconnected("p1");

        assert!(consumer.provider().is_none());
        let err = handle.await.unwrap().unwrap_err();
        assert_eq!(err.to_string(), "provider disconnected");
    }

    #[tokio::test]
    async fn disconnect_of_unrelated_peer_keeps_lock() {
        let (send, _sent) = fake_send();
        let consumer = Consumer::new(send);
        consumer.handle_message(
            "p1",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: None,
                services: None,
                voices: None,
            },
        );

        consumer.on_peer_disconnected("someone-else");

        assert_eq!(consumer.provider().unwrap().node_id, "p1");
    }

    #[tokio::test]
    async fn wait_for_provider_before_and_after_lock_in() {
        let (send, _sent) = fake_send();
        let consumer = Consumer::new(send);
        let c2 = consumer.clone();

        let handle =
            tokio::spawn(async move { c2.wait_for_provider(Duration::from_secs(5)).await });
        sleep(Duration::from_millis(30)).await;
        consumer.handle_message(
            "p1",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: Some(vec!["m1".into()]),
                services: None,
                voices: None,
            },
        );

        let info = handle.await.unwrap().unwrap();
        assert_eq!(info.node_id, "p1");

        // Already locked in: returns immediately, well within a tiny timeout.
        let info2 = consumer
            .wait_for_provider(Duration::from_millis(10))
            .await
            .unwrap();
        assert_eq!(info2.node_id, "p1");
    }

    #[tokio::test]
    async fn wait_for_provider_times_out_when_none_found() {
        let (send, _sent) = fake_send();
        let consumer = Consumer::new(send);
        let err = consumer
            .wait_for_provider(Duration::from_millis(40))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no provider found"));
    }

    #[tokio::test]
    async fn events_from_a_non_provider_peer_are_dropped() {
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);
        let c2 = consumer.clone();
        let handle = tokio::spawn(async move {
            c2.request(
                "provider1",
                vec![chat("hi")],
                None,
                Duration::from_millis(300),
                None,
            )
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let id = last_request_id(&sent);
        consumer.handle_message(
            "attacker",
            &ProtocolMessage::LlmResponseDone {
                tool_calls: None,
                id: id.clone(),
                content: Some("forged".into()),
            },
        );
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseDone {
                tool_calls: None,
                id,
                content: Some("real".into()),
            },
        );
        assert_eq!(handle.await.unwrap().unwrap(), "real");
    }

    fn hello() -> ProtocolMessage {
        ProtocolMessage::ProviderHello {
            model_info: None,
            models: None,
            services: Some(vec!["chat".into()]),
            voices: None,
        }
    }

    use crate::net::session::AuthenticatedPeer;

    fn did_a() -> String {
        crate::identity::did_for_seed(1)
    }

    #[test]
    fn empty_allowlist_pins_first_provider_but_flags_untrusted() {
        let (send, _sent) = fake_send();
        let consumer = Consumer::new(send);
        consumer.handle_message("stranger", &hello());
        let info = consumer.provider().unwrap();
        assert_eq!(info.node_id, "stranger");
        assert!(!info.trusted);
        assert!(info.did.is_none());
    }

    #[test]
    fn allowlist_ignores_unverified_provider() {
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);
        consumer.set_trusted_providers(vec![did_a()]);
        consumer.handle_message("stranger", &hello());
        assert!(consumer.provider().is_none());
        assert!(sent.lock().unwrap().is_empty());
    }

    #[test]
    fn allowlist_accepts_verified_did_and_node_id_entries() {
        for entry in [did_a(), crate::identity::node_id_for_did(&did_a())] {
            let (send, _sent) = fake_send();
            let consumer = Consumer::new(send);
            consumer.set_trusted_providers(vec![entry]);
            let node = crate::identity::node_id_for_did(&did_a());
            // A stranger first must not take the slot.
            consumer.handle_message("stranger", &hello());
            // Nor may someone who only claims the trusted node id.
            consumer.handle_message(&node, &hello());
            assert!(consumer.provider().is_none());
            consumer.handle_message(AuthenticatedPeer::for_test("room", &did_a()), &hello());
            let info = consumer.provider().unwrap();
            assert_eq!(info.node_id, node);
            assert!(info.trusted);
            assert_eq!(info.did.as_deref(), Some(did_a().as_str()));
        }
    }

    #[test]
    fn node_id_entry_does_not_match_unverified_claim() {
        // A node id entry matches only through a verified DID.
        assert!(!provider_matches(&["d1a9220e96a8afd0".into()], None));
    }

    #[test]
    fn tightening_allowlist_drops_untrusted_pinned_provider() {
        let (send, _sent) = fake_send();
        let consumer = Consumer::new(send);
        consumer.handle_message("stranger", &hello());
        assert!(consumer.provider().is_some());
        consumer.set_trusted_providers(vec![did_a()]);
        assert!(consumer.provider().is_none());
    }

    #[tokio::test]
    async fn oversized_done_content_is_rejected() {
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);
        let c2 = consumer.clone();
        let handle = tokio::spawn(async move {
            c2.request(
                "provider1",
                vec![chat("hi")],
                None,
                Duration::from_secs(5),
                None,
            )
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let id = last_request_id(&sent);
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseDone {
                tool_calls: None,
                id,
                content: Some("x".repeat(MAX_RESPONSE_BYTES + 1)),
            },
        );
        let err = handle.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("maximum size"), "{err}");
    }

    // ---- tool calling -------------------------------------------------

    fn tool_opts() -> ToolOptions {
        ToolOptions {
            reasoning_effort: None,
            tools: Some(serde_json::json!([{"type":"function","function":{"name":"f"}}])),
            tool_choice: None,
        }
    }

    fn locked(services: Option<Vec<String>>) -> (Arc<Consumer>, Sent) {
        let (send, sent) = fake_send();
        let consumer = Consumer::new(send);
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::ProviderHello {
                model_info: None,
                models: None,
                services,
                voices: None,
            },
        );
        sent.lock().unwrap().clear();
        (consumer, sent)
    }

    #[tokio::test]
    async fn tools_are_refused_before_sending_to_a_provider_without_the_capability() {
        for services in [None, Some(vec!["chat".to_string()])] {
            let (consumer, sent) = locked(services);
            let err = consumer
                .request_tools(
                    "provider1",
                    vec![chat("hi")],
                    tool_opts(),
                    None,
                    Duration::from_millis(200),
                    None,
                )
                .await
                .expect_err("must refuse");
            assert!(err.downcast_ref::<ToolsUnsupported>().is_some(), "{err:#}");
            assert!(sent.lock().unwrap().is_empty(), "nothing may be sent");
        }
        // Tool-role / tool_calls messages alone also count as tool use.
        let (consumer, sent) = locked(Some(vec!["chat".to_string()]));
        let mut m = chat("r");
        m.role = "tool".into();
        m.tool_call_id = Some("c".into());
        let err = consumer
            .request_tools(
                "provider1",
                vec![m],
                ToolOptions::default(),
                None,
                Duration::from_millis(200),
                None,
            )
            .await
            .expect_err("must refuse");
        assert!(err.downcast_ref::<ToolsUnsupported>().is_some());
        assert!(sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn plain_chat_still_works_against_a_provider_without_tools() {
        let (consumer, sent) = locked(Some(vec!["chat".to_string()]));
        let c2 = consumer.clone();
        let handle = tokio::spawn(async move {
            c2.request_tools(
                "provider1",
                vec![chat("hi")],
                ToolOptions::default(),
                None,
                Duration::from_millis(500),
                None,
            )
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let id = last_request_id(&sent);
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseDone {
                id,
                content: Some("ok".into()),
                tool_calls: None,
            },
        );
        assert_eq!(handle.await.unwrap().unwrap().content, "ok");
    }

    #[tokio::test]
    async fn tools_are_sent_and_tool_calls_returned_with_the_capability() {
        let (consumer, sent) = locked(Some(vec!["chat".to_string(), "tools".to_string()]));
        let c2 = consumer.clone();
        let handle = tokio::spawn(async move {
            c2.request_tools(
                "provider1",
                vec![chat("hi")],
                tool_opts(),
                None,
                Duration::from_millis(500),
                None,
            )
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let id = last_request_id(&sent);
        {
            let sent = sent.lock().unwrap();
            match &sent.last().unwrap().1 {
                ProtocolMessage::LlmRequest { tools, .. } => assert_eq!(*tools, tool_opts().tools),
                other => panic!("unexpected {other:?}"),
            }
        }
        let calls = serde_json::json!([{"id":"c1","type":"function",
            "function":{"name":"f","arguments":"{}"}}]);
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseDone {
                id,
                content: Some(String::new()),
                tool_calls: Some(calls.clone()),
            },
        );
        let out = handle.await.unwrap().unwrap();
        assert_eq!(out.content, "");
        assert_eq!(out.tool_calls, Some(calls));
    }

    #[tokio::test]
    async fn oversized_tool_calls_in_done_are_rejected() {
        let (consumer, sent) = locked(Some(vec!["chat".to_string(), "tools".to_string()]));
        let c2 = consumer.clone();
        let handle = tokio::spawn(async move {
            c2.request_tools(
                "provider1",
                vec![chat("hi")],
                tool_opts(),
                None,
                Duration::from_millis(500),
                None,
            )
            .await
        });
        sleep(Duration::from_millis(20)).await;
        let id = last_request_id(&sent);
        let many: Vec<_> = (0..=protocol::MAX_TOOL_CALLS)
            .map(|i| serde_json::json!({"id": format!("c{i}")}))
            .collect();
        consumer.handle_message(
            "provider1",
            &ProtocolMessage::LlmResponseDone {
                id,
                content: None,
                tool_calls: Some(serde_json::Value::Array(many)),
            },
        );
        assert!(handle.await.unwrap().is_err());
    }

    #[test]
    fn trusted_node_ids_match_either_id_of_the_did() {
        let did = did_a();
        let bound = crate::identity::key_bound_node_id_for_did(&did);
        for entry in [crate::identity::node_id_for_did(&did), bound.clone()] {
            let (send, _sent) = fake_send();
            let consumer = Consumer::new(send);
            consumer.set_trusted_providers(vec![entry]);
            consumer.handle_message(&bound, &hello());
            assert!(consumer.provider().is_none());
            let peer = AuthenticatedPeer::key_bound_for_test("room", &did);
            consumer.handle_message(peer, &hello());
            assert_eq!(consumer.provider().unwrap().node_id, bound);
        }
        for wrong in crate::identity::wrong_node_ids_for_did(&did) {
            assert!(!provider_matches(&[wrong], Some(&did)));
        }
    }
}
