//! mistai oai_* v1: base64 the entire body, then split the encoded string.
//! Metadata lives on seq 0. Reassembly and replies are bound to the sender.
//! Opt-in chat streaming encodes each response chunk independently.
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine;
use futures_util::{StreamExt, stream};
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use super::chat_proxy::{self, Endpoint as RawEndpoint, Reply, Usage};
pub(super) use super::endpoints::media_kind;
#[cfg(test)]
pub(super) use super::endpoints::media_kinds;
use super::endpoints::{self, Deadline, Model};
use super::protocol::{self, ProtocolMessage};
use super::{SendFn, provider::JobLimiter};
use crate::authz::{Action, Authorized, Denied, Service};
use crate::config::ResolvedModel;
use crate::net::session::{self, Purpose, Sender};

pub(super) const CHUNK_SIZE: usize = 12 * 1024;
pub(super) const MAX_BASE64_CHARS: usize = 24 * 1024 * 1024;
/// Decoded body cap for one tunnel request or response (18 MiB).
pub(super) const MAX_BYTES: usize = MAX_BASE64_CHARS / 4 * 3;
/// HTTP-direct image results may exceed the room tunnel's body cap.
pub(super) const MAX_IMAGE_RESPONSE_BYTES: usize = 128 * 1024 * 1024;
pub(super) const IMAGE_EDIT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub(super) const MEDIA_SUBMIT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Motion endpoints: a cold start may first build an inference plan (minutes).
const MOTION_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// tc-ai-api passthrough: deadline for a synchronous (`background` not
/// `true`) `POST /3d/generations`, above the upstream's 30-minute JOB_TIMEOUT.
pub(super) const GEN3D_SYNC_TIMEOUT: Duration = Duration::from_secs(35 * 60);
/// Deadline for one `/3d/generations/<id>/content` range window.
pub(super) const CONTENT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Size of one content range window fetched through a relay.
pub(super) const CONTENT_WINDOW: u64 = 8 * 1024 * 1024;
const MAX_BUFFERS: usize = 32;
const MAX_PER_PEER: usize = 4;
const MAX_TOTAL_CHARS: usize = 48 * 1024 * 1024;
/// Refused request ids a provider remembers, for one peer and in total.
const MAX_REFUSED_PER_PEER: usize = 256;
const MAX_REFUSED: usize = 4096;
const TIMEOUT: Duration = Duration::from_secs(120);
/// Requests a provider runs at a time for one peer. Consumers wait for a free
/// slot instead of sending a request that would be refused.
const MAX_REQUESTS_PER_PEER: usize = 2;
const TOO_MANY_REQUESTS: &str = "Too many concurrent OAI requests.";
const TOO_MANY_PENDING: &str = "Too many pending OAI requests.";
/// Longest wait for a slot, including retries after a refusal.
const QUEUE_TIMEOUT: Duration = Duration::from_secs(60);
const BUSY_RETRY_MAX: Duration = Duration::from_secs(2);
pub(super) const RESPONSE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_SEQ: u64 = (MAX_BASE64_CHARS / CHUNK_SIZE) as u64;
// Negotiated streaming can have short chunks; retain both a byte and a
// message-count limit independently of upstream event sizes.
const MAX_CHAT_SEQ: u64 = 65_536;
const CHAT_STREAM_CONTENT_TYPE: &str = "application/json; mistl-stream=1";
const MAX_JOB_BINDINGS: usize = 1024;
const MAX_JOBS_PER_PEER: usize = 64;
const JOB_TTL: Duration = Duration::from_secs(25 * 60 * 60);
const SKELETON_PREFIX: &str = "/motion/skeletons/";

pub(super) fn valid_media_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Binding key includes the family, but excludes the content suffix and query.
pub(super) fn media_job_key(path: &str) -> Option<(&str, bool)> {
    let (prefix, _) = media_kind(path)?;
    let bare = path.split('?').next()?;
    let rest = bare.strip_prefix(prefix)?.strip_prefix('/')?;
    let (key, id, content) = match rest.strip_suffix("/content") {
        Some(id) => (&bare[..bare.len() - "/content".len()], id, true),
        None => (bare, rest, false),
    };
    valid_media_id(id).then_some((key, content))
}

pub(super) fn media_job_allowed(method: &str, path: &str) -> bool {
    media_kind(path).is_some() && endpoints::lookup(path).is_some_and(|e| e.allows(method, path))
}

pub(super) fn binding_key(family: &str, id: &str) -> Option<String> {
    if family == "/3d/generations" {
        valid_job_id(id).then(|| id.to_string())
    } else {
        valid_media_id(id).then(|| format!("{family}/{id}"))
    }
}

pub(super) fn binding_in_family(family: &str, key: &str) -> bool {
    if family == "/3d/generations" {
        valid_job_id(key)
    } else {
        key.strip_prefix(family)
            .is_some_and(|rest| rest.starts_with('/'))
    }
}

pub(super) fn image_post(path: &str) -> bool {
    endpoints::lookup(path).is_some_and(|e| e.deadline == Deadline::Image)
}

pub(super) fn is_motion_catalog(path: &str) -> bool {
    endpoints::lookup(path).is_some_and(|e| e.model == Model::Catalog)
}

pub(super) fn motion_catalog_model(path: &str) -> std::result::Result<String, TunnelResponse> {
    use super::api_server::percent_decode;

    let invalid = || {
        json_response(
            400,
            serde_json::json!({"error": {
                "message":"invalid motion model parameter", "type":"invalid_request_error",
                "code":"invalid_request", "param":"model"
            }}),
        )
        .expect("small error response")
    };
    // URL parsers drop raw tabs and newlines, so the upstream could read
    // another model than the one checked here.
    if path.bytes().any(|b| b.is_ascii_control()) {
        return Err(invalid());
    }
    if let Some(segment) = path.strip_prefix(SKELETON_PREFIX) {
        // They also read `\` as `/` and cut the path at `#`.
        if segment.contains(['\\', '#', ' ']) {
            return Err(invalid());
        }
        return percent_decode(segment)
            .filter(|s| {
                !s.trim().is_empty() && !s.contains('/') && !matches!(s.as_str(), "." | "..")
            })
            .ok_or_else(invalid);
    }
    let Some((_, query)) = path.split_once('?') else {
        return Err(missing_model());
    };
    if query.contains('#') {
        return Err(invalid());
    }
    let mut models = query.split('&').filter_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (percent_decode(key).as_deref() == Some("model")).then_some(value)
    });
    let model = models.next().ok_or_else(missing_model)?;
    if models.next().is_some() {
        return Err(invalid());
    }
    percent_decode(&model.replace('+', " "))
        .ok_or_else(invalid)
        .and_then(|model| {
            if model.trim().is_empty() {
                Err(missing_model())
            } else {
                Ok(model)
            }
        })
}

pub(super) fn motion_catalog_path(path: &str, model: &str) -> Result<String> {
    if !path.starts_with(SKELETON_PREFIX) {
        return Ok(path.to_string());
    }
    // HTTP clients normalize dot segments, including percent-encoded dots.
    if model.is_empty() || matches!(model, "." | "..") {
        bail!("request_rejected");
    }
    let mut path = SKELETON_PREFIX.to_string();
    for byte in model.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            path.push(byte as char);
        } else {
            use std::fmt::Write;
            write!(&mut path, "%{byte:02X}").expect("writing to String");
        }
    }
    Ok(path)
}

/// Rewrites top-level members of a JSON object body without re-serializing
/// the rest: `set` replaces a member in place (or appends it), `remove`
/// drops it. Nested values are copied verbatim, so key order survives --
/// decision upstreams (`/systemone`) present `choice` criteria in the order
/// the client wrote them, while a `Value` round-trip would sort the keys.
pub(super) fn rewrite_object(
    bytes: &[u8],
    set: &[(&str, Value)],
    remove: &[&str],
) -> Result<Vec<u8>> {
    use serde::de::{Deserializer, MapAccess, Visitor};
    use serde_json::value::RawValue;

    struct Members(Vec<(String, Box<RawValue>)>);
    impl<'de> serde::Deserialize<'de> for Members {
        fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = Members;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("a JSON object")
                }
                fn visit_map<A: MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> std::result::Result<Members, A::Error> {
                    let mut out = Vec::new();
                    while let Some(entry) = map.next_entry::<String, Box<RawValue>>()? {
                        out.push(entry);
                    }
                    Ok(Members(out))
                }
            }
            d.deserialize_map(V)
        }
    }

    let Members(members) = serde_json::from_slice(bytes).context("request_rejected")?;
    // Preserve the raw body when the routed fields already match. Collapse
    // duplicates of rewritten fields so routing and upstream see one value.
    let already_matches = set.iter().all(|(key, value)| {
        let mut matches = members.iter().filter(|(member, _)| member == key);
        matches.next().is_some_and(|(_, raw)| {
            serde_json::from_str::<Value>(raw.get()).as_ref().ok() == Some(value)
        }) && matches.next().is_none()
    });
    if already_matches
        && !members
            .iter()
            .any(|(key, _)| remove.contains(&key.as_str()))
    {
        return Ok(bytes.to_vec());
    }
    let mut out = String::from("{");
    let mut written: Vec<&str> = Vec::new();
    let push = |out: &mut String, key: &str, raw: &str| {
        if out.len() > 1 {
            out.push(',');
        }
        out.push_str(&Value::String(key.to_string()).to_string());
        out.push(':');
        out.push_str(raw);
    };
    for (key, raw) in &members {
        if remove.contains(&key.as_str()) || written.contains(&key.as_str()) {
            continue;
        }
        match set.iter().find(|(k, _)| k == key) {
            Some((k, value)) => {
                push(&mut out, key, &value.to_string());
                written.push(k);
            }
            None => push(&mut out, key, raw.get()),
        }
    }
    for (key, value) in set {
        if !written.contains(key) {
            push(&mut out, key, &value.to_string());
        }
    }
    out.push('}');
    Ok(out.into_bytes())
}

pub(super) fn chunks(bytes: &[u8]) -> Vec<String> {
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    if encoded.is_empty() {
        return vec![String::new()];
    }
    encoded
        .as_bytes()
        .chunks(CHUNK_SIZE)
        .map(|s| String::from_utf8(s.to_vec()).expect("base64 ASCII"))
        .collect()
}

async fn send_chat_message(
    send: &SendFn,
    room: Option<&str>,
    peer: &str,
    msg: ProtocolMessage,
) -> Result<()> {
    if let Some(room) = room {
        session::send_wait(room, peer, Purpose::Ai, protocol::encode(&msg)).await
    } else {
        send(peer, msg);
        tokio::task::yield_now().await;
        Ok(())
    }
}

#[derive(Default)]
struct Assembly {
    authorized: Option<Authorized>,
    parts: BTreeMap<u64, String>,
    last: Option<u64>,
    chars: usize,
    path: String,
    method: String,
    content_type: String,
}

impl Assembly {
    fn push(&mut self, seq: u64, last: bool, data: String) -> Result<bool> {
        if seq > MAX_SEQ || data.len() > CHUNK_SIZE || !data.is_ascii() {
            bail!("request_too_large");
        }
        if self.parts.contains_key(&seq) {
            return Ok(false);
        }
        if self.chars.saturating_add(data.len()) > MAX_BASE64_CHARS {
            bail!("request_too_large");
        }
        if self
            .last
            .is_some_and(|end| seq > end || (last && seq != end))
        {
            bail!("request_rejected");
        }
        if last {
            if self.parts.keys().any(|n| *n > seq) {
                bail!("request_rejected");
            }
            self.last = Some(seq);
        }
        self.chars += data.len();
        self.parts.insert(seq, data);
        Ok(self.last.is_some_and(|n| self.parts.len() as u64 == n + 1))
    }

    fn decode(self) -> Result<Vec<u8>> {
        let encoded: String = self.parts.into_values().collect();
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .context("Failed to decode request body.")
    }
}

type Resolver = Arc<dyn Fn(&str, &Value) -> Result<Option<ResolvedModel>> + Send + Sync>;

struct JobBinding {
    peer: String,
    target: ResolvedModel,
    at: Instant,
}

#[derive(Default)]
struct JobBindings(HashMap<String, JobBinding>);

impl JobBindings {
    fn prune(&mut self) {
        self.prune_at(Instant::now());
    }

    fn prune_at(&mut self, now: Instant) {
        self.0
            .retain(|_, binding| now.duration_since(binding.at) < JOB_TTL);
    }

    fn bind(&mut self, id: String, peer: &str, target: ResolvedModel) {
        self.prune();
        // A colliding upstream id must never transfer ownership to another peer.
        if self.0.get(&id).is_some_and(|b| b.peer != peer) {
            return;
        }
        self.0.remove(&id);
        if self.0.values().filter(|b| b.peer == peer).count() >= MAX_JOBS_PER_PEER {
            self.evict_oldest(Some(peer));
        }
        if self.0.len() >= MAX_JOB_BINDINGS {
            self.evict_oldest(None);
        }
        self.0.insert(
            id,
            JobBinding {
                peer: peer.to_string(),
                target,
                at: Instant::now(),
            },
        );
    }

    fn evict_oldest(&mut self, peer: Option<&str>) {
        let oldest = self
            .0
            .iter()
            .filter(|(_, b)| peer.is_none_or(|peer| b.peer == peer))
            .min_by_key(|(_, b)| b.at)
            .map(|(id, _)| id.clone());
        if let Some(id) = oldest {
            self.0.remove(&id);
        }
    }

    fn target(&mut self, id: &str, peer: &str) -> Option<ResolvedModel> {
        self.prune();
        self.0
            .get(id)
            .filter(|b| b.peer == peer)
            .map(|b| b.target.clone())
    }

    fn remove(&mut self, id: &str, peer: &str) {
        self.prune();
        if self.0.get(id).is_some_and(|b| b.peer == peer) {
            self.0.remove(id);
        }
    }
}

/// Requests refused while their chunks may still be arriving. A refusal is
/// final: the consumer sends the request again under a new id, so late chunks
/// must neither take up a buffer nor complete the refused request.
#[derive(Default)]
struct Refused(HashMap<(String, String), Instant>);

impl Refused {
    /// Whether the request was refused. Its chunks are still coming, so keep it.
    fn contains(&mut self, key: &(String, String), now: Instant) -> bool {
        match self.0.get_mut(key) {
            Some(at) if now.duration_since(*at) < TIMEOUT => {
                *at = now;
                true
            }
            _ => false,
        }
    }

    fn insert(&mut self, key: (String, String), now: Instant) {
        self.0.retain(|_, at| now.duration_since(*at) < TIMEOUT);
        if self.0.keys().filter(|(peer, _)| *peer == key.0).count() >= MAX_REFUSED_PER_PEER {
            self.evict_oldest(Some(&key.0));
        }
        if self.0.len() >= MAX_REFUSED {
            self.evict_oldest(None);
        }
        self.0.insert(key, now);
    }

    fn evict_oldest(&mut self, peer: Option<&str>) {
        let oldest = self
            .0
            .iter()
            .filter(|((p, _), _)| peer.is_none_or(|peer| p == peer))
            .min_by_key(|(_, at)| **at)
            .map(|(key, _)| key.clone());
        if let Some(key) = oldest {
            self.0.remove(&key);
        }
    }
}

pub(super) struct TunnelProvider {
    send: SendFn,
    resolve: Resolver,
    pending: Mutex<HashMap<(String, String), (Instant, Assembly)>>,
    refused: Mutex<Refused>,
    active_chats: Mutex<HashMap<(String, String), CancellationToken>>,
    jobs: JobLimiter,
    bindings: Mutex<JobBindings>,
    chat_effort: Option<String>,
}

struct ActiveChatGuard<'a> {
    chats: &'a Mutex<HashMap<(String, String), CancellationToken>>,
    key: (String, String),
}

impl Drop for ActiveChatGuard<'_> {
    fn drop(&mut self) {
        self.chats.lock().expect("oai chats lock").remove(&self.key);
    }
}

impl TunnelProvider {
    pub fn new(send: SendFn, resolve: Resolver) -> Arc<Self> {
        Arc::new(Self {
            send,
            resolve,
            pending: Mutex::new(HashMap::new()),
            refused: Mutex::new(Refused::default()),
            active_chats: Mutex::new(HashMap::new()),
            jobs: JobLimiter::new(8),
            bindings: Mutex::new(JobBindings::default()),
            chat_effort: None,
        })
    }

    pub fn with_chat_effort(mut self: Arc<Self>, effort: Option<String>) -> Arc<Self> {
        Arc::get_mut(&mut self)
            .expect("new tunnel provider")
            .chat_effort = effort;
        self
    }

    pub fn drop_peer(&self, from: &str) {
        self.pending
            .lock()
            .expect("oai pending lock")
            .retain(|(peer, _), _| peer != from);
        for ((peer, _), cancel) in self.active_chats.lock().expect("oai chats lock").iter() {
            if peer == from {
                cancel.cancel();
            }
        }
    }

    /// Call while holding `pending` when more chunks can arrive.
    fn refuse(&self, key: (String, String)) {
        self.refused
            .lock()
            .expect("oai refused lock")
            .insert(key, Instant::now());
    }

    fn error(&self, from: &str, id: String, message: &str, code: Option<&str>) {
        (self.send)(
            from,
            ProtocolMessage::OaiError {
                id,
                message: message.into(),
                code: code.map(String::from),
            },
        );
    }

    fn upstream_error(&self, from: &str, id: String, err: anyhow::Error) {
        let code = err.to_string();
        let known = matches!(
            code.as_str(),
            "unsupported_path" | "model_not_shared" | "request_rejected" | "request_too_large"
        );
        tracing::debug!(%err, "ai: OAI upstream failed");
        self.error(
            from,
            id,
            if known {
                &code
            } else {
                "OAI upstream request failed."
            },
            known.then_some(code.as_str()),
        );
    }

    async fn send_buffered(
        &self,
        room: Option<&str>,
        from: &str,
        id: &str,
        response: TunnelResponse,
    ) -> Result<()> {
        let chunk_bytes = CHUNK_SIZE / 4 * 3;
        let count = response.body.len().div_ceil(chunk_bytes).max(1);
        for seq in 0..count {
            let start = seq * chunk_bytes;
            let end = (start + chunk_bytes).min(response.body.len());
            let data = base64::engine::general_purpose::STANDARD.encode(&response.body[start..end]);
            send_chat_message(
                &self.send,
                room,
                from,
                ProtocolMessage::OaiResponse {
                    id: id.into(),
                    seq: seq as u64,
                    last: seq + 1 == count,
                    data,
                    status: (seq == 0).then_some(response.status),
                    content_type: (seq == 0).then(|| response.content_type.clone()),
                },
            )
            .await?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub async fn handle_message(&self, from: &str, msg: ProtocolMessage) {
        let _ = self.handle_message_in_room(None, from, msg).await;
    }

    pub async fn handle_message_in_room(
        &self,
        room: Option<&str>,
        from: impl Into<Sender>,
        msg: ProtocolMessage,
    ) -> std::result::Result<(), Denied> {
        let sender = from.into();
        let from = sender.node();
        let ProtocolMessage::OaiRequest {
            id,
            seq,
            last,
            data,
            path,
            method,
            content_type,
        } = msg
        else {
            return Ok(());
        };
        if id.len() > 256
            || path.as_ref().is_some_and(|p| p.len() > 256)
            || method.as_ref().is_some_and(|m| m.len() > 16)
            || content_type.as_ref().is_some_and(|c| c.len() > 256)
        {
            self.error(
                from,
                id,
                "Request exceeded the maximum allowed size.",
                Some("request_too_large"),
            );
            return Ok(());
        }
        if self
            .active_chats
            .lock()
            .expect("oai chats lock")
            .contains_key(&(from.to_string(), id.clone()))
        {
            return Ok(());
        }
        let ready = {
            let mut pending = self.pending.lock().expect("oai pending lock");
            let now = Instant::now();
            pending.retain(|_, (at, _)| now.duration_since(*at) < TIMEOUT);
            let key = (from.to_string(), id.clone());
            if self
                .refused
                .lock()
                .expect("oai refused lock")
                .contains(&key, now)
            {
                return Ok(());
            }
            let authorized = if pending.contains_key(&key) {
                None
            } else {
                match crate::authz::authorize_p2p(Service::Ai, Action::Infer, &sender, None) {
                    Ok(authorized) => Some(authorized.with_op("oai")),
                    Err(denied) => {
                        self.error(from, id, &denied.message, Some(denied.code));
                        return Err(denied);
                    }
                }
            };
            let total: usize = pending.values().map(|(_, a)| a.chars).sum();
            if (!pending.contains_key(&key)
                && (pending.len() >= MAX_BUFFERS
                    || pending.keys().filter(|(peer, _)| peer == from).count() >= MAX_PER_PEER))
                || total.saturating_add(data.len()) > MAX_TOTAL_CHARS
            {
                pending.remove(&key);
                self.refuse(key);
                self.error(from, id, TOO_MANY_PENDING, Some("request_rejected"));
                return Ok(());
            }
            let (at, assembly) = pending.entry(key.clone()).or_insert_with(|| {
                (
                    now,
                    Assembly {
                        authorized,
                        ..Assembly::default()
                    },
                )
            });
            *at = now;
            // Later chunks never override seq 0 metadata, including duplicates.
            if seq == 0 && !assembly.parts.contains_key(&0) {
                assembly.path = path.unwrap_or_default();
                assembly.method = method.unwrap_or_else(|| "POST".into());
                assembly.content_type = content_type.unwrap_or_else(|| "application/json".into());
            }
            match assembly.push(seq, last, data) {
                Ok(false) => return Ok(()),
                Ok(true) => pending.remove(&key).expect("complete assembly").1,
                Err(err) => {
                    pending.remove(&key);
                    self.refuse(key);
                    let code = err.to_string();
                    self.error(from, id, "Invalid or oversized OAI request.", Some(&code));
                    return Ok(());
                }
            }
        };
        let Some(_job) = self.jobs.try_acquire(from, MAX_REQUESTS_PER_PEER) else {
            self.refuse((from.to_string(), id.clone()));
            self.error(from, id, TOO_MANY_REQUESTS, Some("request_rejected"));
            return Ok(());
        };
        let mut authorized = ready.authorized.clone().expect("authorized OAI assembly");
        let path = ready.path.clone();
        let method = ready.method.clone();
        let content_type = ready.content_type.clone();
        if let Some(endpoint) = endpoints::lookup(&path) {
            authorized = authorized.with_op(endpoint.tunnel_op);
        }
        let mut usage = Usage::new(RawEndpoint::from_path(&path).unwrap_or_default());
        let result = match ready.decode() {
            Ok(bytes) => {
                let body = if super::multipart::is_multipart(&content_type) {
                    // The authorization and metering model is the same text
                    // part the dispatch path will use for upstream routing.
                    super::multipart::Form::parse(&bytes, &content_type)
                        .ok()
                        .and_then(|form| form.model(&bytes))
                        .map(|model| serde_json::json!({"model":model}))
                        .unwrap_or(Value::Null)
                } else {
                    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
                };
                let catalog_model = is_motion_catalog(&path)
                    .then(|| motion_catalog_model(&path).ok())
                    .flatten();
                let model = catalog_model
                    .as_deref()
                    .or_else(|| body.get("model").and_then(Value::as_str));
                authorized = authorized.with_model(model);
                let deadline = relay_deadline(&method, &path, &body);
                if method == "POST"
                    && let Some(endpoint) = RawEndpoint::from_path(&path)
                    && content_type == CHAT_STREAM_CONTENT_TYPE
                    && body["stream"] == true
                {
                    let key = (from.to_string(), id.clone());
                    let cancel = CancellationToken::new();
                    {
                        let mut active = self.active_chats.lock().expect("oai chats lock");
                        if active.contains_key(&key) {
                            return Ok(());
                        }
                        active.insert(key.clone(), cancel.clone());
                    }
                    let _guard = ActiveChatGuard {
                        chats: &self.active_chats,
                        key,
                    };
                    let transfer = async {
                        let reply = self.open_raw(endpoint, &bytes, &body).await?;
                        drop(bytes);
                        drop(body);
                        self.send_chat_stream(room, from, &id, reply, &mut usage)
                            .await
                    };
                    let result = tokio::select! {
                        _ = cancel.cancelled() => None,
                        result = tokio::time::timeout(TIMEOUT, transfer) =>
                            Some(result.context("OAI upstream request timed out").and_then(|r| r)),
                    };
                    usage.record_tokens();
                    authorized.record(1, usage.chars);
                    if let Some(Err(err)) = result {
                        self.upstream_error(from, id, err);
                    }
                    return Ok(());
                }
                tokio::time::timeout(
                    deadline,
                    self.dispatch(from, &method, &path, &content_type, &bytes),
                )
                .await
            }
            Err(err) => Ok(Err(err)),
        };
        if let Ok(Ok(response)) = &result
            && RawEndpoint::from_path(&path).is_some()
        {
            if response.content_type.starts_with("text/event-stream") {
                usage.sse(&response.body);
            } else {
                usage.json(&response.body);
            }
        }
        usage.record_tokens();
        authorized.record(1, usage.chars);
        match result {
            Ok(Ok(response)) => {
                let reliable_room = RawEndpoint::from_path(&path).and(room);
                let result = tokio::time::timeout(
                    TIMEOUT,
                    self.send_buffered(reliable_room, from, &id, response),
                )
                .await
                .context("OAI response transfer timed out")
                .and_then(|r| r);
                if let Err(err) = result {
                    self.upstream_error(from, id, err);
                }
            }
            Ok(Err(err)) => self.upstream_error(from, id, err),
            Err(_) => self.error(from, id, "OAI upstream request timed out.", None),
        }
        Ok(())
    }

    pub(super) async fn open_raw(
        &self,
        endpoint: RawEndpoint,
        bytes: &[u8],
        body: &Value,
    ) -> Result<Reply> {
        if !body.is_object() {
            bail!("request_rejected");
        }
        if endpoint != RawEndpoint::Chat
            && body["model"].as_str().is_none_or(|m| m.trim().is_empty())
        {
            let response = missing_model();
            return Ok(Reply {
                status: response.status,
                content_type: response.content_type,
                body: stream::once(async move { Ok(response.body.into()) }).boxed(),
            });
        }
        let target = (self.resolve)(endpoint.path(), body)?.context("unsupported_path")?;
        let payload = chat_proxy::payload_for(
            endpoint,
            bytes,
            body,
            &target.model,
            self.chat_effort.clone(),
        )?;
        chat_proxy::upstream_for(
            endpoint,
            &target.base_url,
            &target.api_key,
            payload,
            TIMEOUT,
        )
        .await
    }

    pub(super) fn has_chat_target(&self, model: Option<&str>) -> bool {
        (self.resolve)(
            RawEndpoint::current().path(),
            &serde_json::json!({"model": model}),
        )
        .is_ok_and(|target| target.is_some())
    }

    async fn send_chat_stream(
        &self,
        room: Option<&str>,
        from: &str,
        id: &str,
        mut reply: Reply,
        usage: &mut Usage,
    ) -> Result<()> {
        let mut seq = 0;
        // A JSON error or non-SSE response is still returned as-is, including
        // status and content type. Only actual SSE needs incremental delivery.
        if !reply.is_sse() {
            let response = reply.buffered().await?;
            usage.json(&response.body);
            return self.send_buffered(room, from, id, response).await;
        }
        let message = |seq, data, last| ProtocolMessage::OaiResponse {
            id: id.into(),
            seq,
            last,
            data,
            status: (seq == 0).then_some(reply.status),
            content_type: (seq == 0).then(|| reply.content_type.clone()),
        };
        while let Some(chunk) = reply.body.next().await {
            let chunk = chunk?;
            usage.sse(&chunk);
            for part in chunk.chunks(CHUNK_SIZE / 4 * 3) {
                if seq >= MAX_CHAT_SEQ {
                    bail!("request_too_large");
                }
                send_chat_message(
                    &self.send,
                    room,
                    from,
                    message(
                        seq,
                        base64::engine::general_purpose::STANDARD.encode(part),
                        false,
                    ),
                )
                .await?;
                seq += 1;
            }
        }
        send_chat_message(&self.send, room, from, message(seq, String::new(), true)).await?;
        Ok(())
    }

    async fn dispatch(
        &self,
        from: &str,
        method: &str,
        path: &str,
        content_type: &str,
        bytes: &[u8],
    ) -> Result<TunnelResponse> {
        let media = media_kind(path);
        if media.is_some() && !media_job_allowed(method, path) {
            return Ok(media_job_not_found());
        }
        let (path, range) = split_range(path)?;
        let job_path = generation_path(&path).or_else(|| media_job_key(&path));
        let endpoint = endpoints::lookup(&path)
            .filter(|e| e.tunnel)
            .context("unsupported_path")?;
        if path.starts_with("/3d/generations/") && job_path.is_none() {
            return Ok(generation_not_found());
        }
        if !endpoint.allows(method, &path) {
            bail!("request_rejected");
        }
        let model_post = endpoint.model_post(&path);
        let catalog = endpoint.model == Model::Catalog;
        if let Some((id, content)) = job_path {
            let target = self
                .bindings
                .lock()
                .expect("oai bindings lock")
                .target(id, from);
            let Some(target) = target else {
                return Ok(if media.is_some() {
                    media_job_not_found()
                } else {
                    generation_not_found()
                });
            };
            let mut response = forward_with(
                &target.base_url,
                &target.api_key,
                method,
                &path,
                None,
                range,
                relay_deadline(method, &path, &Value::Null),
            )
            .await?;
            if response.status == 404
                || (method == "DELETE" && (200..300).contains(&response.status))
            {
                self.bindings
                    .lock()
                    .expect("oai bindings lock")
                    .remove(id, from);
            }
            if !content && media.is_none() {
                relativize_response(&mut response)?;
            }
            return Ok(response);
        }
        if method == "GET" && (path == "/3d/generations" || media.is_some()) {
            return self.list_generations(from, &path).await;
        }
        if catalog {
            let model = match motion_catalog_model(&path) {
                Ok(model) => model,
                Err(response) => return Ok(response),
            };
            let body = serde_json::json!({"model": model});
            let target = (self.resolve)(&path, &body)?.context("unsupported_path")?;
            let path = motion_catalog_path(&path, &target.model)?;
            return forward_with(
                &target.base_url,
                &target.api_key,
                method,
                &path,
                None,
                None,
                relay_deadline(method, &path, &Value::Null),
            )
            .await;
        }
        let kind = endpoint.post_body(&path);
        let multipart = super::multipart::is_multipart(content_type);
        let form = if multipart {
            if method != "POST" || !kind.raw_multipart() {
                bail!("request_rejected");
            }
            if bytes.len() > kind.cap(true).min(MAX_BYTES) {
                bail!("request_too_large");
            }
            Some(
                super::multipart::Form::parse(bytes, content_type)
                    .map_err(|_| anyhow::anyhow!("request_rejected"))?,
            )
        } else {
            if kind.multipart_only() {
                bail!("request_rejected");
            }
            None
        };
        let body: Value = if let Some(ref form) = form {
            let Some(model) = form.model(bytes) else {
                return Ok(missing_model());
            };
            serde_json::json!({"model":model})
        } else if bytes.is_empty() {
            Value::Null
        } else {
            if !content_type.to_ascii_lowercase().contains("json") {
                bail!("request_rejected");
            }
            serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("request_rejected"))?
        };
        if method == "POST"
            && let Some(endpoint) = RawEndpoint::from_path(&path)
        {
            return self
                .open_raw(endpoint, bytes, &body)
                .await?
                .buffered()
                .await;
        }
        let generation = path == "/3d/generations";
        let image = image_post(&path);
        if model_post && endpoint.model == Model::Explicit {
            let object = body.as_object().context("request_rejected")?;
            // No built-in default: routing needs an explicit model id.
            if object
                .get("model")
                .and_then(Value::as_str)
                .is_none_or(|m| m.trim().is_empty())
            {
                return Ok(missing_model());
            }
        }
        let target = (self.resolve)(&path, &body)?.context("unsupported_path")?;
        let payload = if let Some(form) = form {
            Some(
                form.rewrite_model(bytes.to_vec(), &target.model, kind.cap(true).min(MAX_BYTES))
                    .map_err(|message| {
                        anyhow::anyhow!(if message == "request_too_large" {
                            message
                        } else {
                            "request_rejected"
                        })
                    })?,
            )
        } else if method == "POST" {
            let set = [("model", Value::String(target.model.clone()))];
            let remove: &[&str] = if model_post { &[] } else { &["temperature"] };
            Some(rewrite_object(bytes, &set, remove)?)
        } else {
            None
        };
        if !model_post {
            return forward(&target.base_url, &target.api_key, method, &path, payload).await;
        }
        let deadline = relay_deadline(method, &path, &body);
        let response = if multipart {
            forward_multipart(
                &target.base_url,
                &target.api_key,
                &path,
                payload.expect("multipart payload"),
                content_type,
                deadline,
                MAX_BYTES,
            )
            .await
        } else {
            forward_with(
                &target.base_url,
                &target.api_key,
                method,
                &path,
                payload,
                None,
                deadline,
            )
            .await
        };
        if image {
            return match response {
                Err(err) if err.to_string() == "request_too_large" => json_response(
                    502,
                    serde_json::json!({"error": {
                        "message": if path == "/images/edits" {
                            "image result exceeds the room relay limit; request a smaller scale or a compressed output_format"
                        } else {
                            "image result exceeds the room relay limit; request fewer or smaller images"
                        },
                        "type":"api_error", "code":"response_too_large"
                    }}),
                ),
                response => response,
            };
        }
        if !generation && media.is_none() {
            return response;
        }
        let mut response = response?;
        if (matches!(response.status, 200 | 202) || media.is_some() && response.status == 201)
            && let Ok(job) = serde_json::from_slice::<Value>(&response.body)
            && let Some(key) = job
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| binding_key(&path, id))
        {
            self.bindings
                .lock()
                .expect("oai bindings lock")
                .bind(key, from, target);
        }
        if generation {
            relativize_response(&mut response)?;
        }
        Ok(response)
    }

    async fn list_generations(&self, from: &str, family: &str) -> Result<TunnelResponse> {
        let generation = family == "/3d/generations";
        let mut targets = Vec::new();
        {
            let mut bindings = self.bindings.lock().expect("oai bindings lock");
            bindings.prune();
            for (_, binding) in bindings
                .0
                .iter()
                .filter(|(key, b)| b.peer == from && binding_in_family(family, key))
            {
                if !targets
                    .iter()
                    .any(|t: &ResolvedModel| same_target(t, &binding.target))
                {
                    targets.push(binding.target.clone());
                }
            }
        }
        let mut jobs = Vec::new();
        let mut size = 0usize;
        for target in targets {
            let Ok(response) =
                forward(&target.base_url, &target.api_key, "GET", family, None).await
            else {
                continue;
            };
            if !(200..300).contains(&response.status) {
                continue;
            }
            let Ok(mut body) = serde_json::from_slice::<Value>(&response.body) else {
                continue;
            };
            if generation {
                relativize_job_urls(&mut body);
            }
            let Some(data) = body.get_mut("data").and_then(Value::as_array_mut) else {
                continue;
            };
            let mut bindings = self.bindings.lock().expect("oai bindings lock");
            bindings.prune();
            for job in data.drain(..) {
                let Some(id) = job.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let Some(key) = binding_key(family, id) else {
                    continue;
                };
                if !bindings
                    .0
                    .get(&key)
                    .is_some_and(|b| b.peer == from && same_target(&b.target, &target))
                    || jobs.iter().any(|j: &Value| j["id"].as_str() == Some(id))
                {
                    continue;
                }
                size = size.saturating_add(serde_json::to_vec(&job)?.len());
                if size > MAX_BYTES {
                    bail!("request_too_large");
                }
                jobs.push(job);
            }
        }
        jobs.sort_by_key(|job| std::cmp::Reverse(job_created(job, generation)));
        json_response(200, serde_json::json!({"object":"list", "data":jobs}))
    }
}

pub(super) fn job_created(job: &Value, generation: bool) -> u64 {
    if generation {
        job["created"].as_u64().unwrap_or(0)
    } else {
        job["created_at"]
            .as_u64()
            .or_else(|| job["created"].as_u64())
            .unwrap_or(0)
    }
}

fn same_target(a: &ResolvedModel, b: &ResolvedModel) -> bool {
    a.base_url == b.base_url && a.api_key == b.api_key
}

fn valid_job_id(id: &str) -> bool {
    id.strip_prefix("gen3d_").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    })
}

pub(super) fn generation_path(path: &str) -> Option<(&str, bool)> {
    let suffix = path.strip_prefix("/3d/generations/")?;
    let (id, content) = match suffix.strip_suffix("/content") {
        Some(id) => (id, true),
        None => (suffix, false),
    };
    valid_job_id(id).then_some((id, content))
}

fn json_response(status: u16, body: Value) -> Result<TunnelResponse> {
    let body = serde_json::to_vec(&body)?;
    if body.len() > MAX_BYTES {
        bail!("request_too_large");
    }
    Ok(TunnelResponse {
        status,
        content_type: "application/json".into(),
        body,
    })
}

/// 400 for a model-routed relay request without a model id.
pub(super) fn missing_model() -> TunnelResponse {
    json_response(
        400,
        serde_json::json!({"error": {
            "message":"`model` is required", "type":"invalid_request_error",
            "code":"missing_required_parameter", "param":"model"
        }}),
    )
    .expect("small error response")
}

fn generation_not_found() -> TunnelResponse {
    json_response(
        404,
        serde_json::json!({"error": {
            "message":"generation not found", "type":"invalid_request_error",
            "code":"not_found", "param":"id"
        }}),
    )
    .expect("small error response")
}

pub(super) fn media_job_not_found() -> TunnelResponse {
    json_response(
        404,
        serde_json::json!({"error": {
            "message":"job not found", "type":"invalid_request_error",
            "code":"not_found", "param":"id"
        }}),
    )
    .expect("small error response")
}

fn relativize_response(response: &mut TunnelResponse) -> Result<()> {
    if let Ok(mut body) = serde_json::from_slice::<Value>(&response.body) {
        relativize_job_urls(&mut body);
        let bytes = serde_json::to_vec(&body)?;
        if bytes.len() > MAX_BYTES {
            bail!("request_too_large");
        }
        response.body = bytes;
    }
    Ok(())
}

/// Sends one buffered request to an OpenAI-compatible upstream and reads the
/// reply (status, content type, body) under the tunnel's size cap.
pub(super) async fn forward(
    base_url: &str,
    api_key: &str,
    method: &str,
    path: &str,
    payload: Option<Vec<u8>>,
) -> Result<TunnelResponse> {
    forward_with(base_url, api_key, method, path, payload, None, TIMEOUT).await
}

/// [`forward`] with an explicit `Range: bytes=start-end` header and deadline.
/// `path` may include a query string to forward upstream.
pub(super) async fn forward_with(
    base_url: &str,
    api_key: &str,
    method: &str,
    path: &str,
    payload: Option<Vec<u8>>,
    range: Option<(u64, u64)>,
    timeout: Duration,
) -> Result<TunnelResponse> {
    forward_capped(
        base_url, api_key, method, path, payload, range, timeout, MAX_BYTES,
    )
    .await
}

/// [`forward_with`] with an explicit response body cap.
pub(super) async fn forward_capped(
    base_url: &str,
    api_key: &str,
    method: &str,
    path: &str,
    payload: Option<Vec<u8>>,
    range: Option<(u64, u64)>,
    timeout: Duration,
    cap: usize,
) -> Result<TunnelResponse> {
    let payload = payload.map(bytes::Bytes::from);
    #[derive(serde::Deserialize)]
    struct ImageFormat {
        response_format: Option<String>,
    }
    let image = method == "POST" && image_post(path);
    let wants_base64 = image
        && payload
            .as_deref()
            .and_then(|body| serde_json::from_slice::<ImageFormat>(body).ok())
            .is_some_and(|format| format.response_format.as_deref() == Some("b64_json"));
    let mut response = forward_once(
        base_url,
        api_key,
        method,
        path,
        payload.clone(),
        "application/json",
        range,
        timeout,
        cap,
    )
    .await?;
    // Keep the format hint for backends that support it, but retry once
    // without it when an image endpoint explicitly rejects the parameter.
    if image
        && matches!(response.status, 400 | 422)
        && response
            .body
            .windows(b"response_format".len())
            .any(|word| word.eq_ignore_ascii_case(b"response_format"))
        && let Some(payload) = payload
        && let Ok(retry) = rewrite_object(&payload, &[], &["response_format"])
        && retry.as_slice() != payload.as_ref()
    {
        drop(response);
        drop(payload);
        response = forward_once(
            base_url,
            api_key,
            method,
            path,
            Some(retry.into()),
            "application/json",
            range,
            timeout,
            cap,
        )
        .await?;
    }
    if wants_base64 && response.status == 200 {
        let download_timeout = timeout.min(TIMEOUT);
        match tokio::time::timeout(
            download_timeout,
            inline_image_urls(&mut response, base_url, api_key, download_timeout, cap),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) if err.to_string() == "request_too_large" => {
                return json_response(
                    502,
                    serde_json::json!({"error": {
                        "message": "image result exceeds the response size limit",
                        "type": "api_error", "code": "response_too_large"
                    }}),
                );
            }
            _ => {
                // Do not expose download URLs (which may contain credentials).
                return json_response(
                    502,
                    serde_json::json!({"error": {
                        "message": "could not fetch the upstream image result",
                        "type": "api_error", "code": "image_fetch_failed"
                    }}),
                );
            }
        }
    }
    Ok(response)
}

/// Resolve image URLs on the provider, before the response crosses the wire.
/// Bound the aggregate encoded images as well as the resulting JSON body.
async fn inline_image_urls(
    response: &mut TunnelResponse,
    base_url: &str,
    api_key: &str,
    timeout: Duration,
    cap: usize,
) -> Result<()> {
    let Ok(mut body) = serde_json::from_slice::<Value>(&response.body) else {
        return Ok(());
    };
    let Some(data) = body.get_mut("data").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    let cap = cap.min(MAX_IMAGE_RESPONSE_BYTES);
    let mut remaining = cap;
    let mut changed = false;
    for item in data {
        let Some(object) = item.as_object_mut() else {
            continue;
        };
        if object.get("b64_json").is_some_and(|value| !value.is_null())
            || !object.contains_key("url")
        {
            continue;
        }
        let url = object.remove("url").expect("image URL exists");
        let url = url.as_str().context("invalid image URL")?;
        let bytes = if let Some((scheme, data)) = url.split_once(':')
            && scheme.eq_ignore_ascii_case("data")
        {
            let (metadata, encoded) = data.split_once(',').context("invalid data URL")?;
            if !metadata
                .rsplit_once(';')
                .is_some_and(|(_, encoding)| encoding.eq_ignore_ascii_case("base64"))
            {
                bail!("invalid data URL");
            }
            if encoded.len() > remaining {
                bail!("request_too_large");
            }
            base64::engine::general_purpose::STANDARD.decode(encoded)?
        } else {
            // Every three downloaded bytes require four base64 characters.
            fetch_image_url(url, base_url, api_key, timeout, remaining / 4 * 3).await?
        };
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        remaining = remaining
            .checked_sub(encoded.len())
            .context("request_too_large")?;
        object.insert("b64_json".into(), Value::String(encoded));
        changed = true;
    }
    if changed {
        let body = serde_json::to_vec(&body)?;
        if body.len() > cap {
            bail!("request_too_large");
        }
        response.body = body;
        response.content_type = "application/json".into();
    }
    Ok(())
}

async fn fetch_image_url(
    url: &str,
    base_url: &str,
    api_key: &str,
    timeout: Duration,
    cap: usize,
) -> Result<Vec<u8>> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()?;
    let upstream = reqwest::Url::parse(base_url)?;
    let mut url = reqwest::Url::parse(url)?;
    // Check each redirect; the upstream key is only for the configured origin.
    for hops in 0..=3 {
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            bail!("invalid image URL");
        }
        let mut request = client.get(url.clone());
        if url.origin() == upstream.origin() && !api_key.trim().is_empty() {
            request = request.bearer_auth(api_key);
        }
        let mut response = request.send().await?;
        if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            if hops == 3 {
                bail!("too many image redirects");
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .context("missing image redirect location")?
                .to_str()?;
            url = url.join(location)?;
            continue;
        }
        if !response.status().is_success() {
            bail!("image download failed");
        }
        if response.content_length().is_some_and(|n| n > cap as u64) {
            bail!("request_too_large");
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if bytes.len().saturating_add(chunk.len()) > cap {
                bail!("request_too_large");
            }
            bytes.extend_from_slice(&chunk);
        }
        return Ok(bytes);
    }
    bail!("too many image redirects")
}

/// Standard multipart is an opaque body after model resolution. Unlike
/// the JSON image adapter, do not retry with edited form fields.
pub(super) async fn forward_multipart(
    base_url: &str,
    api_key: &str,
    path: &str,
    body: Vec<u8>,
    content_type: &str,
    timeout: Duration,
    cap: usize,
) -> Result<TunnelResponse> {
    forward_once(
        base_url,
        api_key,
        "POST",
        path,
        Some(body.into()),
        content_type,
        None,
        timeout,
        cap,
    )
    .await
}

async fn forward_once(
    base_url: &str,
    api_key: &str,
    method: &str,
    path: &str,
    payload: Option<bytes::Bytes>,
    content_type: &str,
    range: Option<(u64, u64)>,
    timeout: Duration,
    cap: usize,
) -> Result<TunnelResponse> {
    // `no_proxy()`: upstreams are usually loopback (e.g. Ollama), and a
    // proxy from the environment would break those requests.
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()?;
    let url = format!("{}{path}", base_url.trim_end_matches('/'));
    let mut request = client.request(reqwest::Method::from_bytes(method.as_bytes())?, url);
    if !api_key.trim().is_empty() {
        request = request.bearer_auth(api_key);
    }
    if let Some((start, end)) = range {
        request = request.header(reqwest::header::RANGE, format!("bytes={start}-{end}"));
    }
    // Request bodies are bounded by their source: tunnel reassembly caps
    // peer bodies at MAX_BYTES, the local API caps its own (3D JSON can
    // legitimately exceed MAX_BYTES on an HTTP-direct route).
    if let Some(payload) = payload.filter(|_| method == "POST") {
        request = request
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(payload);
    }
    let mut response = request.send().await?;
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_string();
    if response.content_length().is_some_and(|n| n > cap as u64) {
        bail!("request_too_large");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len().saturating_add(chunk.len()) > cap {
            bail!("request_too_large");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(TunnelResponse {
        status,
        content_type,
        body,
    })
}

/// Deadline for one tc-ai-api passthrough request. `path` may carry a query.
/// `body` is the parsed JSON body (`Value::Null` if none).
pub(super) fn relay_deadline(method: &str, path: &str, body: &Value) -> Duration {
    let path = path.split('?').next().unwrap_or(path);
    if generation_path(path)
        .or_else(|| media_job_key(path))
        .is_some_and(|(_, content)| content)
    {
        return CONTENT_TIMEOUT;
    }
    let Some(endpoint) = endpoints::lookup(path).filter(|e| e.allows(method, path)) else {
        return TIMEOUT;
    };
    match endpoint.deadline {
        Deadline::Image => IMAGE_EDIT_TIMEOUT,
        Deadline::Media if method == "POST" && path == endpoint.path => MEDIA_SUBMIT_TIMEOUT,
        Deadline::Gen3d
            if method == "POST" && path == endpoint.path && body["background"] != true =>
        {
            GEN3D_SYNC_TIMEOUT
        }
        Deadline::Motion => MOTION_TIMEOUT,
        _ => TIMEOUT,
    }
}

/// Splits `/3d/generations/<id>/content?range=<start>-<end>` into the bare
/// path and the inclusive byte range. Preserve the clips query for upstream.
pub(super) fn split_range(path: &str) -> Result<(String, Option<(u64, u64)>)> {
    let Some((bare, query)) = path.split_once('?') else {
        return Ok((path.to_string(), None));
    };
    if bare == "/motion/clips" {
        return Ok((path.to_string(), None));
    }
    if media_kind(bare).is_some() {
        if !media_job_key(bare).is_some_and(|(_, content)| content) {
            bail!("request_rejected");
        }
        let mut variant = None;
        let mut range = None;
        for pair in query.split('&') {
            if let Some(value) = pair.strip_prefix("variant=")
                && variant.is_none()
                && (1..=32).contains(&value.len())
                && value
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            {
                variant = Some(value);
            } else if let Some(value) = pair.strip_prefix("range=")
                && range.is_none()
            {
                range = Some(parse_range(value)?);
            } else {
                bail!("request_rejected");
            }
        }
        return Ok((
            variant.map_or_else(|| bare.to_string(), |v| format!("{bare}?variant={v}")),
            range,
        ));
    }
    if !generation_path(bare).is_some_and(|(_, content)| content) {
        bail!("request_rejected");
    }
    Ok((
        bare.to_string(),
        Some(parse_range(
            query.strip_prefix("range=").context("request_rejected")?,
        )?),
    ))
}

fn parse_range(range: &str) -> Result<(u64, u64)> {
    let (start, end) = range.split_once('-').context("request_rejected")?;
    let decimal = |s: &str| -> Result<u64> {
        if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
            bail!("request_rejected");
        }
        s.parse().context("request_rejected")
    };
    let start = decimal(start)?;
    let end = decimal(end)?;
    if end < start || end - start >= CONTENT_WINDOW {
        bail!("request_rejected");
    }
    Ok((start, end))
}

/// Rewrites every 3D job's `data[].url` (in a job, a sync response or a
/// `{"object":"list","data":[job...]}` list) to the host-free relative form
/// `/3d/generations/<id>/content`, so no upstream address leaks.
pub(super) fn relativize_job_urls(body: &mut Value) {
    if body["object"] == "list" {
        if let Some(jobs) = body.get_mut("data").and_then(Value::as_array_mut) {
            for job in jobs {
                relativize_job_urls(job);
            }
        }
        return;
    }
    let Some(id) = body
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| valid_job_id(id))
    else {
        return;
    };
    let url = format!("/3d/generations/{id}/content");
    if let Some(data) = body.get_mut("data").and_then(Value::as_array_mut) {
        for entry in data {
            if let Some(object) = entry.as_object_mut()
                && let Some(value) = object.get_mut("url")
            {
                *value = Value::String(url.clone());
            }
        }
    }
}

pub(super) struct TunnelResponse {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

/// The provider had no free slot in time. The request was not started.
#[derive(Debug)]
pub(super) struct ProviderBusy;

impl std::fmt::Display for ProviderBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the AI provider is busy; try again later")
    }
}

impl std::error::Error for ProviderBusy {}

/// Only a refusal made before the provider started the request is
/// [`ProviderBusy`], as that is sent again. `responding` is whether any part of
/// a response has arrived.
fn remote_error(message: String, code: Option<String>, responding: bool) -> anyhow::Error {
    if !responding
        && code.as_deref() == Some("request_rejected")
        && (message == TOO_MANY_REQUESTS || message == TOO_MANY_PENDING)
    {
        return ProviderBusy.into();
    }
    anyhow::anyhow!("{message} ({})", code.unwrap_or_default())
}

/// Backoff after a refusal. Other rooms and other peers use the provider too,
/// so a request can be refused even while this consumer holds a slot.
struct BusyRetry {
    until: tokio::time::Instant,
    delay: Duration,
}

impl BusyRetry {
    fn new(timeout: Duration) -> Self {
        Self {
            until: tokio::time::Instant::now() + timeout.min(QUEUE_TIMEOUT),
            delay: Duration::from_millis(100),
        }
    }

    /// Whether to send the refused request again, after waiting.
    async fn again(&mut self, error: &anyhow::Error) -> bool {
        if !error.is::<ProviderBusy>() || tokio::time::Instant::now() + self.delay >= self.until {
            return false;
        }
        tokio::time::sleep(self.delay).await;
        self.delay = (self.delay * 2).min(BUSY_RETRY_MAX);
        true
    }
}

pub(super) struct TunnelConsumer {
    send: SendFn,
    room: Option<String>,
    /// First come, first served slots of each provider.
    slots: Mutex<HashMap<String, Arc<Semaphore>>>,
    pending: Mutex<HashMap<String, (String, mpsc::Sender<ProtocolMessage>)>>,
}

struct PendingGuard<'a> {
    consumer: &'a TunnelConsumer,
    id: String,
}

struct ChatReceiver {
    consumer: Arc<TunnelConsumer>,
    id: String,
    rx: mpsc::Receiver<ProtocolMessage>,
    parts: BTreeMap<u64, ChatPiece>,
    seq: u64,
    last: Option<u64>,
    bytes: usize,
    deadline: tokio::time::Instant,
    /// Held until the stream ends, as the provider's job is.
    slot: Option<OwnedSemaphorePermit>,
}

struct ChatPiece {
    body: bytes::Bytes,
    status: Option<u16>,
    content_type: Option<String>,
}

impl Drop for ChatReceiver {
    fn drop(&mut self) {
        self.consumer
            .pending
            .lock()
            .expect("oai consumer lock")
            .remove(&self.id);
    }
}

impl ChatReceiver {
    async fn next(&mut self) -> Result<Option<ChatPiece>> {
        let deadline = if self.seq == 0 {
            self.deadline
        } else {
            self.deadline
                .min(tokio::time::Instant::now() + RESPONSE_IDLE_TIMEOUT)
        };
        loop {
            if self.last.is_some_and(|last| self.seq > last) {
                return Ok(None);
            }
            if let Some(piece) = self.parts.remove(&self.seq) {
                self.seq += 1;
                return Ok(Some(piece));
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("OAI response stalled");
            }
            let msg = tokio::time::timeout_at(deadline, self.rx.recv())
                .await
                .context("OAI response stalled")?
                .context("OAI response closed")?;
            match msg {
                ProtocolMessage::OaiError { message, code, .. } => {
                    let responding = self.seq > 0 || !self.parts.is_empty();
                    return Err(remote_error(message, code, responding));
                }
                ProtocolMessage::OaiResponse {
                    seq,
                    last,
                    data,
                    status,
                    content_type,
                    ..
                } => {
                    if seq < self.seq || self.parts.contains_key(&seq) {
                        continue;
                    }
                    if self
                        .last
                        .is_some_and(|end| seq > end || (last && seq != end))
                        || self.parts.len() >= MAX_SEQ as usize + 1
                    {
                        bail!("invalid OAI response");
                    }
                    if last {
                        if self.parts.keys().any(|n| *n > seq) {
                            bail!("invalid OAI response");
                        }
                        self.last = Some(seq);
                    }
                    // Old buffered responses split one base64 string at
                    // multiples of four; those chunks also decode separately.
                    let body = base64::engine::general_purpose::STANDARD.decode(data)?;
                    self.bytes = self.bytes.saturating_add(body.len());
                    if self.bytes > MAX_BYTES {
                        bail!("request_too_large");
                    }
                    self.parts.insert(
                        seq,
                        ChatPiece {
                            body: body.into(),
                            status,
                            content_type,
                        },
                    );
                }
                _ => bail!("Unexpected OAI response"),
            }
        }
    }
}
impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.consumer
            .pending
            .lock()
            .expect("oai consumer lock")
            .remove(&self.id);
    }
}

/// The provider replied (or left) before the whole request was sent, so the
/// remaining chunks are of no use to it.
fn answered(rx: &mpsc::Receiver<ProtocolMessage>) -> bool {
    !rx.is_empty() || rx.is_closed()
}

impl TunnelConsumer {
    pub fn new(send: SendFn) -> Arc<Self> {
        Arc::new(Self {
            send,
            room: None,
            slots: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
        })
    }
    pub fn in_room(mut self: Arc<Self>, room: String) -> Arc<Self> {
        Arc::get_mut(&mut self).expect("new tunnel consumer").room = Some(room);
        self
    }
    #[cfg(test)]
    pub(super) fn pending_count(&self) -> usize {
        self.pending.lock().unwrap().len()
    }
    pub fn reject_all(&self) {
        self.pending.lock().expect("oai consumer lock").clear();
        for (_, slots) in self.slots.lock().expect("oai slots lock").drain() {
            slots.close();
        }
    }
    pub fn drop_peer(&self, from: &str) {
        self.pending
            .lock()
            .expect("oai consumer lock")
            .retain(|_, (peer, _)| peer != from);
        if let Some(slots) = self.slots.lock().expect("oai slots lock").remove(from) {
            slots.close();
        }
    }
    async fn slot(&self, peer: &str, retry: &BusyRetry) -> Result<OwnedSemaphorePermit> {
        let slots = self
            .slots
            .lock()
            .expect("oai slots lock")
            .entry(peer.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(MAX_REQUESTS_PER_PEER)))
            .clone();
        match tokio::time::timeout_at(retry.until, slots.acquire_owned()).await {
            Ok(slot) => slot.context("OAI response closed"),
            Err(_) => Err(ProviderBusy.into()),
        }
    }
    pub fn handle_message(&self, from: &str, msg: &ProtocolMessage) {
        let (id, valid) = match msg {
            ProtocolMessage::OaiResponse {
                id,
                data,
                seq,
                content_type,
                ..
            } => (
                id,
                data.len() <= CHUNK_SIZE
                    && *seq <= MAX_CHAT_SEQ
                    && content_type.as_ref().is_none_or(|s| s.len() <= 256),
            ),
            ProtocolMessage::OaiError { id, message, code } => (
                id,
                message.len() <= 4096 && code.as_ref().is_none_or(|s| s.len() <= 256),
            ),
            _ => return,
        };
        let mut pending = self.pending.lock().expect("oai consumer lock");
        if let Some((peer, tx)) = pending.get(id) {
            if peer != from {
                return;
            }
            if !valid || tx.try_send(msg.clone()).is_err() {
                pending.remove(id);
            }
        }
    }
    pub async fn request(
        &self,
        peer: &str,
        path: &str,
        body: &[u8],
        timeout: Duration,
    ) -> Result<TunnelResponse> {
        let method = if path == "/models" { "GET" } else { "POST" };
        self.request_method(peer, method, path, body, timeout.min(TIMEOUT))
            .await
    }

    /// Open the raw chat response at sequence zero and yield contiguous
    /// decoded chunks as they arrive. Sender binding and queue caps are the
    /// same as for buffered requests; dropping the body unregisters the id.
    pub async fn request_chat(
        self: &Arc<Self>,
        peer: &str,
        body: &[u8],
        streaming: bool,
        timeout: Duration,
    ) -> Result<Reply> {
        self.request_raw(RawEndpoint::current(), peer, body, streaming, timeout)
            .await
    }

    pub(super) async fn request_raw(
        self: &Arc<Self>,
        endpoint: RawEndpoint,
        peer: &str,
        body: &[u8],
        streaming: bool,
        timeout: Duration,
    ) -> Result<Reply> {
        if body.len() > MAX_BYTES {
            bail!("OAI request too large");
        }
        let mut retry = BusyRetry::new(timeout);
        let slot = self.slot(peer, &retry).await?;
        let (first, mut receiver) = loop {
            match self
                .send_raw(endpoint, peer, body, streaming, timeout)
                .await
            {
                Err(err) if retry.again(&err).await => {}
                result => break result?,
            }
        };
        receiver.slot = Some(slot);
        let status = first.status.unwrap_or(200);
        let content_type = first
            .content_type
            .unwrap_or_else(|| "application/json".into());
        let body = stream::once(async move { Ok(first.body) })
            .chain(stream::try_unfold(receiver, |mut receiver| async move {
                Ok(receiver.next().await?.map(|piece| (piece.body, receiver)))
            }))
            .boxed();
        Ok(Reply {
            status,
            content_type,
            body,
        })
    }

    /// Sends one raw request and waits for the start of its response.
    async fn send_raw(
        self: &Arc<Self>,
        endpoint: RawEndpoint,
        peer: &str,
        body: &[u8],
        streaming: bool,
        timeout: Duration,
    ) -> Result<(ChatPiece, ChatReceiver)> {
        let id = protocol::random_id();
        let rx = {
            let mut pending = self.pending.lock().expect("oai consumer lock");
            if pending.len() >= 8 {
                return Err(ProviderBusy.into());
            }
            let (tx, rx) = mpsc::channel(MAX_SEQ as usize + 2);
            pending.insert(id.clone(), (peer.to_string(), tx));
            rx
        };
        let mut receiver = ChatReceiver {
            consumer: self.clone(),
            id: id.clone(),
            rx,
            parts: BTreeMap::new(),
            seq: 0,
            last: None,
            bytes: 0,
            deadline: tokio::time::Instant::now() + timeout.min(TIMEOUT),
            slot: None,
        };
        let parts = chunks(body);
        let count = parts.len();
        for (seq, data) in parts.into_iter().enumerate() {
            if answered(&receiver.rx) {
                break;
            }
            tokio::time::timeout_at(
                receiver.deadline,
                send_chat_message(
                    &self.send,
                    self.room.as_deref(),
                    peer,
                    ProtocolMessage::OaiRequest {
                        id: id.clone(),
                        seq: seq as u64,
                        last: seq + 1 == count,
                        data,
                        path: (seq == 0).then(|| endpoint.path().into()),
                        method: (seq == 0).then(|| "POST".into()),
                        content_type: (seq == 0).then(|| {
                            if streaming {
                                CHAT_STREAM_CONTENT_TYPE
                            } else {
                                "application/json"
                            }
                            .into()
                        }),
                    },
                ),
            )
            .await
            .context("OAI request transfer timed out")??;
        }
        let first = receiver.next().await?.context("empty OAI response")?;
        Ok((first, receiver))
    }

    /// Like [`Self::request`] with an explicit method (`GET`/`POST`/`DELETE`)
    /// for the tc-ai-api passthrough paths; GET/DELETE send an empty body.
    pub async fn request_method(
        &self,
        peer: &str,
        method: &str,
        path: &str,
        body: &[u8],
        timeout: Duration,
    ) -> Result<TunnelResponse> {
        self.request_method_with_content_type(peer, method, path, body, "application/json", timeout)
            .await
    }

    pub(super) async fn request_method_with_content_type(
        &self,
        peer: &str,
        method: &str,
        path: &str,
        body: &[u8],
        content_type: &str,
        timeout: Duration,
    ) -> Result<TunnelResponse> {
        if !matches!(method, "GET" | "POST" | "DELETE") || content_type.len() > 256 {
            bail!("request_rejected");
        }
        let body = if method == "POST" { body } else { &[] };
        if body.len() > MAX_BYTES {
            bail!("OAI request too large");
        }
        let mut retry = BusyRetry::new(timeout);
        let _slot = self.slot(peer, &retry).await?;
        loop {
            match self
                .send_buffered(peer, method, path, body, content_type, timeout)
                .await
            {
                Err(err) if retry.again(&err).await => {}
                result => return result,
            }
        }
    }

    /// Sends one request and collects its whole response.
    async fn send_buffered(
        &self,
        peer: &str,
        method: &str,
        path: &str,
        body: &[u8],
        content_type: &str,
        timeout: Duration,
    ) -> Result<TunnelResponse> {
        let id = protocol::random_id();
        let mut rx = {
            let mut pending = self.pending.lock().expect("oai consumer lock");
            if pending.len() >= 8 {
                return Err(ProviderBusy.into());
            }
            // Fit every sequence plus an error without requiring the receiver to poll.
            let (tx, rx) = mpsc::channel(MAX_SEQ as usize + 2);
            pending.insert(id.clone(), (peer.to_string(), tx));
            rx
        };
        let _guard = PendingGuard {
            consumer: self,
            id: id.clone(),
        };
        let parts = chunks(body);
        let count = parts.len();
        let deadline = tokio::time::Instant::now() + timeout.min(GEN3D_SYNC_TIMEOUT);
        for (seq, data) in parts.into_iter().enumerate() {
            if answered(&rx) {
                break;
            }
            tokio::time::timeout_at(
                deadline,
                send_chat_message(
                    &self.send,
                    self.room.as_deref(),
                    peer,
                    ProtocolMessage::OaiRequest {
                        id: id.clone(),
                        seq: seq as u64,
                        last: seq + 1 == count,
                        data,
                        path: (seq == 0).then(|| path.to_string()),
                        method: (seq == 0).then(|| method.to_string()),
                        content_type: (seq == 0).then(|| content_type.to_string()),
                    },
                ),
            )
            .await
            .context("OAI request transfer timed out")??;
        }
        tokio::time::timeout_at(deadline, async {
            let mut assembly = Assembly::default();
            let mut status = 200;
            let mut content_type = "application/json".to_string();
            let mut received_response = false;
            loop {
                // Synchronous generation may wait much longer for its first chunk.
                let message = if received_response {
                    tokio::time::timeout(RESPONSE_IDLE_TIMEOUT, rx.recv())
                        .await
                        .context("OAI response stalled")?
                } else {
                    rx.recv().await
                }
                .context("OAI response closed")?;
                let responding = std::mem::replace(&mut received_response, true);
                match message {
                    ProtocolMessage::OaiError { message, code, .. } => {
                        return Err(remote_error(message, code, responding));
                    }
                    ProtocolMessage::OaiResponse {
                        seq,
                        last,
                        data,
                        status: s,
                        content_type: c,
                        ..
                    } => {
                        if seq == 0 && !assembly.parts.contains_key(&0) {
                            status = s.unwrap_or(200);
                            content_type = c.unwrap_or_else(|| "application/json".into());
                        }
                        if assembly.push(seq, last, data)? {
                            return Ok(TunnelResponse {
                                status,
                                content_type,
                                body: assembly.decode()?,
                            });
                        }
                    }
                    _ => bail!("Unexpected OAI response"),
                }
            }
        })
        .await
        .context("OAI request timed out")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn capture() -> (SendFn, Arc<Mutex<Vec<(String, ProtocolMessage)>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let copy = sent.clone();
        (
            Arc::new(move |peer, msg| copy.lock().unwrap().push((peer.into(), msg))),
            sent,
        )
    }

    fn request(
        id: &str,
        seq: u64,
        last: bool,
        data: String,
        path: Option<&str>,
    ) -> ProtocolMessage {
        ProtocolMessage::OaiRequest {
            id: id.into(),
            seq,
            last,
            data,
            path: path.map(String::from),
            method: None,
            content_type: None,
        }
    }

    const JOB_A: &str = "gen3d_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const JOB_B: &str = "gen3d_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const JOB_C: &str = "gen3d_cccccccccccccccccccccccccccccccc";

    fn fixture_job(id: &str, created: u64) -> Value {
        json!({"id":id, "created":created, "data":[{
            "url":format!("http://localhost:8087/v1/3d/generations/{id}/content"),
            "format":"glb"
        }]})
    }

    fn json_body(response: &TunnelResponse) -> Value {
        serde_json::from_slice(&response.body).unwrap()
    }

    type RecordedRequests = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    async fn mock_upstream(
        replies: Vec<(u16, &'static str, Vec<u8>)>,
    ) -> (ResolvedModel, RecordedRequests, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let copy = recorded.clone();
        let server = tokio::spawn(async move {
            for (status, content_type, body) in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let header_end = loop {
                    let mut buf = [0; 4096];
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(end) = raw.windows(4).position(|s| s == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let headers = String::from_utf8(raw[..header_end].to_vec()).unwrap();
                let length: usize = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|s| s.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                while raw.len() < header_end + length {
                    let mut buf = [0; 4096];
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    raw.extend_from_slice(&buf[..n]);
                }
                copy.lock()
                    .unwrap()
                    .push((headers, raw[header_end..].to_vec()));
                socket.write_all(format!(
                    "HTTP/1.1 {status} Fixture\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()
                ).as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            }
        });
        (
            ResolvedModel {
                base_url: format!("http://{addr}/v1"),
                api_key: "fixture-key".into(),
                model: "served-3d".into(),
                reasoning_effort: None,
                voice: None,
                lang_voices: HashMap::new(),
            },
            recorded,
            server,
        )
    }

    #[test]
    fn range_queries_are_strict_and_bounded() {
        let path = format!("/3d/generations/{JOB_A}/content");
        assert_eq!(split_range(&path).unwrap(), (path.clone(), None));
        assert_eq!(split_range("/models").unwrap(), ("/models".into(), None));
        for (start, end) in [(0, 9), (0, CONTENT_WINDOW - 1), (u64::MAX, u64::MAX)] {
            assert_eq!(
                split_range(&format!("{path}?range={start}-{end}")).unwrap(),
                (path.clone(), Some((start, end)))
            );
        }
        for query in [
            "",
            "range=",
            "range=0-",
            "range=-9",
            "range=9-0",
            "range=+0-9",
            "range=0-+9",
            "range=0-9&x=y",
            "range=0-9?x=y",
            "range=0-9-10",
            "Range=0-9",
            "range=0-18446744073709551616",
            "range=0-8388608",
            "range= 0-9",
            "range=０-9",
        ] {
            assert_eq!(
                split_range(&format!("{path}?{query}"))
                    .unwrap_err()
                    .to_string(),
                "request_rejected"
            );
        }
        for path in [
            "/models",
            "/3d/generations",
            "/3d/generations/invalid/content",
            "/3d/generations/gen3d_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA/content",
        ] {
            assert!(split_range(&format!("{path}?range=0-9")).is_err());
        }
    }

    #[test]
    fn relay_deadlines_distinguish_sync_background_and_content() {
        assert_eq!(
            relay_deadline("POST", "/game/act", &Value::Null),
            Duration::from_secs(120)
        );
        for (method, path) in [
            ("POST", "/motion/inbetween"),
            ("GET", "/motion/clips?model=motion-model"),
            ("GET", "/motion/skeletons/motion-model"),
        ] {
            assert_eq!(relay_deadline(method, path, &Value::Null), MOTION_TIMEOUT);
        }
        for body in [
            Value::Null,
            json!({"background":true}),
            json!({"background":false}),
        ] {
            assert_eq!(
                relay_deadline("POST", "/images/edits", &body),
                IMAGE_EDIT_TIMEOUT
            );
        }
        assert_eq!(
            relay_deadline("GET", "/images/edits", &Value::Null),
            TIMEOUT
        );
        for body in [
            json!({}),
            json!({"background":false}),
            json!({"background":"true"}),
        ] {
            assert_eq!(
                relay_deadline("POST", "/3d/generations", &body),
                GEN3D_SYNC_TIMEOUT
            );
        }
        assert_eq!(
            relay_deadline("POST", "/3d/generations", &json!({"background":true})),
            TIMEOUT
        );
        assert_eq!(
            relay_deadline(
                "GET",
                &format!("/3d/generations/{JOB_A}/content?range=0-9"),
                &Value::Null
            ),
            CONTENT_TIMEOUT
        );
        assert_eq!(
            relay_deadline("GET", "/3d/generations", &Value::Null),
            TIMEOUT
        );
        assert_eq!(
            relay_deadline("POST", "/chat/completions", &Value::Null),
            TIMEOUT
        );
    }

    #[test]
    fn job_urls_are_relativized_in_jobs_sync_results_and_lists() {
        let relative = format!("/3d/generations/{JOB_A}/content");
        let mut job = fixture_job(JOB_A, 1);
        job["data"]
            .as_array_mut()
            .unwrap()
            .push(json!({"b64_json":"AA=="}));
        relativize_job_urls(&mut job);
        assert_eq!(job["data"][0]["url"], relative);
        assert_eq!(job["data"][1], json!({"b64_json":"AA=="}));
        let mut sync = json!({"id":JOB_A, "data":[{"url":"upstream"},{"url":null}], "seed":42});
        relativize_job_urls(&mut sync);
        assert_eq!(sync["data"][0]["url"], relative);
        assert_eq!(sync["data"][1]["url"], relative);
        assert_eq!(sync["seed"], 42);
        let invalid = fixture_job("gen3d_invalid", 3);
        let mut list = json!({"object":"list", "data":[fixture_job(JOB_A, 1), invalid.clone()]});
        relativize_job_urls(&mut list);
        assert_eq!(list["data"][0]["data"][0]["url"], relative);
        assert_eq!(list["data"][1], invalid);
        for mut shape in [
            Value::Null,
            json!([]),
            json!({"data":[{"url":"unchanged"}]}),
            invalid,
        ] {
            let original = shape.clone();
            relativize_job_urls(&mut shape);
            assert_eq!(shape, original);
        }
    }

    #[tokio::test]
    async fn game_and_motion_forward_resolved_models_and_verbatim_responses() {
        let game = serde_json::to_vec_pretty(&fixture_job(JOB_A, 1)).unwrap();
        let csv = b"frame,joint\r\n0,1\r\n".to_vec();
        let replies = vec![
            (202, "application/json", game),
            (200, "text/csv", csv),
            (200, "application/json", b"[ 1, 2 ]".to_vec()),
            (200, "application/json", b"[ \"sample\" ]".to_vec()),
        ];
        let (target, recorded, server) = mock_upstream(replies.clone()).await;
        let (send, _) = capture();
        let provider = TunnelProvider::new(
            send,
            Arc::new(move |path, body| {
                let mut target = target.clone();
                if path == "/game/act" {
                    assert_eq!(body["model"], "game-model");
                    target.model = "resolved-game-model".into();
                } else {
                    assert_eq!(body["model"], "motion-model");
                    target.model = "resolved+motion model".into();
                }
                Ok(Some(target))
            }),
        );
        const CLIPS: &str = "/motion/clips?tag=a+b&model=motion%2Dmodel";
        let cases = [
            (
                "POST",
                "/game/act",
                r#"{"model":"game-model","image":"AA==","game":{"z":2,"a":1}}"#,
            ),
            (
                "POST",
                "/motion/inbetween",
                r#"{"model":"motion-model","target":[1, 0]}"#,
            ),
            ("GET", "/motion/skeletons/motion%2Dmodel", ""),
            ("GET", CLIPS, ""),
        ];
        for ((method, path, body), (status, mime, bytes)) in cases.into_iter().zip(replies) {
            let response = provider
                .dispatch("peer", method, path, "application/json", body.as_bytes())
                .await
                .unwrap();
            assert_eq!(response.status, status);
            assert_eq!(response.content_type, mime);
            assert_eq!(response.body, bytes);
        }
        let response = provider
            .dispatch("peer", "GET", "/motion/clips", "", b"")
            .await
            .unwrap();
        assert_eq!(response.status, 400);
        assert_eq!(
            json_body(&response)["error"]["code"],
            "missing_required_parameter"
        );
        assert!(provider.bindings.lock().unwrap().0.is_empty());
        server.await.unwrap();
        let calls = recorded.lock().unwrap();
        for ((head, body), (request_line, expected_body)) in calls.iter().zip([
            (
                "POST /v1/game/act HTTP/1.1".to_string(),
                r#"{"model":"resolved-game-model","image":"AA==","game":{"z":2,"a":1}}"#,
            ),
            (
                "POST /v1/motion/inbetween HTTP/1.1".to_string(),
                r#"{"model":"resolved+motion model","target":[1, 0]}"#,
            ),
            (
                "GET /v1/motion/skeletons/resolved%2Bmotion%20model HTTP/1.1".to_string(),
                "",
            ),
            (format!("GET /v1{CLIPS} HTTP/1.1"), ""),
        ]) {
            assert_eq!(head.lines().next().unwrap(), request_line);
            assert_eq!(body, expected_body.as_bytes());
        }
    }

    /// URL parsers drop tabs and newlines, so a key split by one is not
    /// `model` to the check but would be a second `model` to the upstream.
    #[tokio::test]
    async fn motion_catalogs_reject_paths_that_url_parsers_rewrite() {
        let clips = ['\t', '\n', '\r', '\0', '\x1f', '\x7f']
            .into_iter()
            .flat_map(|c| {
                [
                    format!("/motion/clips?model=shared&mo{c}del=private"),
                    format!("/motion/clips?mo{c}del=private&model=shared"),
                    format!("/motion/clips?model=shared&%6{c}dodel=private"),
                    format!("/motion/clips?model=sha{c}red"),
                    format!("/motion/clips?model=shared{c}"),
                    format!("/motion/skeletons/sha{c}red"),
                ]
            });
        let skeletons = ["a\\b", "..\\..\\admin", "a#b", "a b", "a ", ".\t."]
            .map(|model| format!("/motion/skeletons/{model}"));
        for path in clips.chain(skeletons) {
            let reply = (200, "application/json", b"[]".to_vec());
            let (target, recorded, server) = mock_upstream(vec![reply]).await;
            let (send, _) = capture();
            let provider =
                TunnelProvider::new(send, Arc::new(move |_, _| Ok(Some(target.clone()))));
            let response = provider
                .dispatch("peer", "GET", &path, "", b"")
                .await
                .unwrap();
            server.abort();
            let upstream: Vec<_> = recorded
                .lock()
                .unwrap()
                .iter()
                .map(|(head, _)| head.lines().next().unwrap().to_string())
                .collect();
            assert!(upstream.is_empty(), "{path:?} was forwarded: {upstream:?}");
            assert_eq!(response.status, 400, "{path:?}");
            assert_eq!(json_body(&response)["error"]["code"], "invalid_request");
        }

        // Percent-encoded forms survive URL parsing and stay one model name.
        for (path, model) in [
            ("/motion/clips?model=a%09b", "a\tb"),
            ("/motion/clips?model=a+b", "a b"),
            ("/motion/skeletons/a%5Cb", "a\\b"),
            ("/motion/skeletons/a%20b%23c", "a b#c"),
        ] {
            assert_eq!(motion_catalog_model(path).ok().as_deref(), Some(model));
        }
    }

    #[tokio::test]
    async fn image_edits_forward_models_and_preserve_binary_and_json_replies() {
        let _guard = crate::authz::TEST_LOCK.lock().await;
        let image: Vec<u8> = (0..CHUNK_SIZE * 2).map(|n| n as u8).collect();
        // Even job-shaped JSON must stay verbatim and never create a binding.
        let json = serde_json::to_vec_pretty(&fixture_job(JOB_A, 1)).unwrap();
        let (mut target, recorded, server) = mock_upstream(vec![
            (200, "image/png", image.clone()),
            (200, "application/json", json.clone()),
            (
                413,
                "application/json",
                br#"{"error":{"message":"too big"}}"#.to_vec(),
            ),
        ])
        .await;
        target.model = "image-model".into();
        let (send, sent) = capture();
        let provider = TunnelProvider::new(
            send,
            Arc::new(move |path, body| {
                assert_eq!(path, "/images/edits");
                assert_eq!(body["model"], "upscale-model");
                Ok(Some(target.clone()))
            }),
        );
        let body = json!({"model":"upscale-model", "image":"data:image/png;base64,AA==",
            "scale":2, "response_format":"binary", "output_format":"png",
            "background":"transparent", "keep_alive":"5m", "temperature":0.7});
        for (status, content_type, expected) in [
            (200, "image/png", image),
            (200, "application/json", json),
            (
                413,
                "application/json",
                br#"{"error":{"message":"too big"}}"#.to_vec(),
            ),
        ] {
            sent.lock().unwrap().clear();
            provider
                .handle_message(
                    "consumer",
                    request(
                        "image",
                        0,
                        true,
                        chunks(&serde_json::to_vec(&body).unwrap()).remove(0),
                        Some("/images/edits"),
                    ),
                )
                .await;
            let sent = sent.lock().unwrap();
            let mut encoded = String::new();
            let count = sent.len();
            for (n, (peer, message)) in sent.iter().enumerate() {
                let ProtocolMessage::OaiResponse {
                    seq,
                    last,
                    data,
                    status: actual_status,
                    content_type: actual_type,
                    ..
                } = message
                else {
                    panic!("image response")
                };
                assert_eq!(peer, "consumer");
                assert_eq!(*seq, n as u64);
                assert_eq!(*last, n + 1 == count);
                assert_eq!(*actual_status, (n == 0).then_some(status));
                assert_eq!(actual_type.as_deref(), (n == 0).then_some(content_type));
                encoded.push_str(data);
            }
            assert_eq!(
                base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .unwrap(),
                expected
            );
            assert!(provider.bindings.lock().unwrap().0.is_empty());
        }
        server.await.unwrap();
        for (headers, bytes) in recorded.lock().unwrap().iter() {
            assert!(headers.starts_with("POST /v1/images/edits "));
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains("authorization: bearer fixture-key")
            );
            let mut expected = body.clone();
            expected["model"] = json!("image-model");
            assert_eq!(serde_json::from_slice::<Value>(bytes).unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn image_edits_require_post_json_and_an_explicit_model() {
        let (send, _) = capture();
        let provider =
            TunnelProvider::new(send, Arc::new(|_, _| panic!("invalid request resolved")));
        for method in ["GET", "DELETE", "PUT"] {
            assert_eq!(
                provider
                    .dispatch("peer", method, "/images/edits", "", b"")
                    .await
                    .err()
                    .unwrap()
                    .to_string(),
                "request_rejected"
            );
        }
        for bytes in [b"".as_slice(), b"[]", b"null", b"invalid"] {
            assert_eq!(
                provider
                    .dispatch("peer", "POST", "/images/edits", "application/json", bytes)
                    .await
                    .err()
                    .unwrap()
                    .to_string(),
                "request_rejected"
            );
        }
        assert!(
            provider
                .dispatch(
                    "peer",
                    "POST",
                    "/images/edits",
                    "text/plain",
                    br#"{"model":"image-model"}"#
                )
                .await
                .is_err()
        );
        for body in [
            json!({}),
            json!({"model":null}),
            json!({"model":""}),
            json!({"model":"  "}),
        ] {
            let response = provider
                .dispatch(
                    "peer",
                    "POST",
                    "/images/edits",
                    "application/json",
                    &serde_json::to_vec(&body).unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status, 400);
            assert_eq!(
                json_body(&response)["error"]["code"],
                "missing_required_parameter"
            );
            assert_eq!(json_body(&response)["error"]["param"], "model");
        }
    }

    #[tokio::test]
    async fn image_edits_oversized_results_return_json_502_with_or_without_content_length() {
        for (path, declared_length) in [
            ("/images/edits", true),
            ("/images/edits", false),
            ("/images/generations", true),
            ("/images/generations", false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let header_end = loop {
                    let mut buf = [0; 4096];
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buf[..n]);
                    if let Some(end) = request.windows(4).position(|s| s == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let request_length: usize = String::from_utf8_lossy(&request[..header_end])
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|n| n.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                while request.len() < header_end + request_length {
                    let mut buf = [0; 4096];
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buf[..n]);
                }
                let length = if declared_length {
                    format!("Content-Length: {}\r\n", MAX_BYTES + 1)
                } else {
                    String::new()
                };
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: image/png\r\n{length}Connection: close\r\n\r\n").as_bytes()).await.unwrap();
                if !declared_length {
                    let _ = socket.write_all(&vec![0xff; MAX_BYTES + 1]).await;
                }
            });
            let (send, _) = capture();
            let provider = TunnelProvider::new(
                send,
                Arc::new(move |_, _| {
                    Ok(Some(ResolvedModel {
                        base_url: format!("http://{addr}/v1"),
                        api_key: String::new(),
                        model: "image-model".into(),
                        reasoning_effort: None,
                        voice: None,
                        lang_voices: HashMap::new(),
                    }))
                }),
            );
            let response = provider
                .dispatch(
                    "peer",
                    "POST",
                    path,
                    "application/json",
                    br#"{"model":"image-model"}"#,
                )
                .await
                .unwrap();
            assert_eq!(response.status, 502);
            assert_eq!(response.content_type, "application/json");
            assert_eq!(
                json_body(&response),
                json!({"error": {
                    "message": if path == "/images/edits" { "image result exceeds the room relay limit; request a smaller scale or a compressed output_format" } else { "image result exceeds the room relay limit; request fewer or smaller images" },
                    "type":"api_error", "code":"response_too_large"
                }})
            );
            assert!(provider.bindings.lock().unwrap().0.is_empty());
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn image_generations_resolve_model_and_preserve_response() {
        let bytes =
            br#"{ "data": [{"b64_json":"YWJj", "url":"https://unused.invalid/image"}] }"#.to_vec();
        let (mut target, recorded, server) =
            mock_upstream(vec![(200, "application/json", bytes.clone())]).await;
        target.model = "image-model".into();
        let (send, _) = capture();
        let provider = TunnelProvider::new(
            send,
            Arc::new(move |path, body| {
                assert_eq!(path, "/images/generations");
                assert_eq!(body["model"], "shared-image-model");
                Ok(Some(target.clone()))
            }),
        );
        let raw = br#"{"model":"shared-image-model","prompt":"hello","n":2,"response_format":"b64_json"}"#;
        let response = provider
            .dispatch(
                "peer",
                "POST",
                "/images/generations",
                "application/json",
                raw,
            )
            .await
            .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, bytes);
        server.await.unwrap();
        let calls = recorded.lock().unwrap();
        assert!(calls[0].0.starts_with("POST /v1/images/generations "));
        assert_eq!(
            serde_json::from_slice::<Value>(&calls[0].1).unwrap(),
            json!({"model":"image-model","prompt":"hello","n":2,"response_format":"b64_json"})
        );
        assert_eq!(
            relay_deadline("POST", "/images/generations", &Value::Null),
            IMAGE_EDIT_TIMEOUT
        );
    }

    #[tokio::test]
    async fn image_posts_inline_upstream_urls_without_cross_origin_key() {
        for path in ["/images/generations", "/images/edits"] {
            let (download, downloads, download_server) =
                mock_upstream(vec![(200, "image/png", b"abc".to_vec())]).await;
            let url = format!("{}/image", download.base_url);
            let (target, _, server) = mock_upstream(vec![(
                200,
                "application/json",
                serde_json::to_vec(&json!({"created": 42, "data": [
                    {"url": url, "revised_prompt": "revised"},
                    {"url": "data:image/png;BASE64,ZGVm", "b64_json": null},
                    {"b64_json": "Z2hp", "url": "https://unused.invalid/image"}
                ]}))
                .unwrap(),
            )])
            .await;
            let response = forward_capped(
                &target.base_url,
                &target.api_key,
                "POST",
                path,
                Some(br#"{"model":"image-model","response_format":"b64_json"}"#.to_vec()),
                None,
                TIMEOUT,
                MAX_IMAGE_RESPONSE_BYTES,
            )
            .await
            .unwrap();
            assert_eq!(response.status, 200);
            assert_eq!(response.content_type, "application/json");
            assert_eq!(
                json_body(&response),
                json!({"created": 42, "data": [
                    {"b64_json": "YWJj", "revised_prompt": "revised"},
                    {"b64_json": "ZGVm"},
                    {"b64_json": "Z2hp", "url": "https://unused.invalid/image"}
                ]})
            );
            server.await.unwrap();
            download_server.await.unwrap();
            let calls = downloads.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert!(calls[0].0.starts_with("GET /v1/image "));
            assert!(!calls[0].0.to_ascii_lowercase().contains("authorization:"));
        }
    }

    #[tokio::test]
    async fn image_url_format_preserves_response_even_after_retry() {
        let raw = br#"{ "data": [{"url":"https://unused.invalid/image"}] }"#;
        for retry in [false, true] {
            let mut replies = Vec::new();
            if retry {
                replies.push((400, "application/json", b"Unknown response_format".to_vec()));
            }
            replies.push((200, "application/json", raw.to_vec()));
            let (target, _, server) = mock_upstream(replies).await;
            let response = forward_capped(
                &target.base_url,
                &target.api_key,
                "POST",
                "/images/generations",
                Some(br#"{"model":"image-model","response_format":"url"}"#.to_vec()),
                None,
                TIMEOUT,
                MAX_IMAGE_RESPONSE_BYTES,
            )
            .await
            .unwrap();
            assert_eq!(response.status, 200);
            assert_eq!(response.body, raw);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn image_posts_inline_urls_after_format_retry() {
        let (target, recorded, server) = mock_upstream(vec![
            (
                422,
                "application/json",
                b"Unsupported response_format".to_vec(),
            ),
            (
                200,
                "application/json",
                br#"{"data":[{"url":"data:image/png;base64,YWJj"}]}"#.to_vec(),
            ),
        ])
        .await;
        let response = forward_capped(
            &target.base_url,
            &target.api_key,
            "POST",
            "/images/generations",
            Some(br#"{"model":"image-model","response_format":"b64_json"}"#.to_vec()),
            None,
            TIMEOUT,
            MAX_IMAGE_RESPONSE_BYTES,
        )
        .await
        .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(
            json_body(&response),
            json!({"data": [{"b64_json": "YWJj"}]})
        );
        server.await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&recorded.lock().unwrap()[1].1).unwrap(),
            json!({"model": "image-model"})
        );
    }

    #[tokio::test]
    async fn image_url_download_errors_return_json_502() {
        for (status, bytes, code) in [
            (200, vec![0; 257], "response_too_large"),
            (404, b"not found".to_vec(), "image_fetch_failed"),
        ] {
            let (download, _, download_server) =
                mock_upstream(vec![(status, "image/png", bytes)]).await;
            let (target, _, server) = mock_upstream(vec![(
                200,
                "application/json",
                serde_json::to_vec(
                    &json!({"data": [{"url": format!("{}/image", download.base_url)}]}),
                )
                .unwrap(),
            )])
            .await;
            let response = forward_capped(
                &target.base_url,
                &target.api_key,
                "POST",
                "/images/generations",
                Some(br#"{"model":"image-model","response_format":"b64_json"}"#.to_vec()),
                None,
                TIMEOUT,
                256,
            )
            .await
            .unwrap();
            assert_eq!(response.status, 502);
            assert_eq!(json_body(&response)["error"]["code"], code);
            server.await.unwrap();
            // The capped reader may close the connection before the fixture finishes writing.
            let _ = download_server.await;
        }
    }

    #[tokio::test]
    async fn image_url_download_budget_is_shared_by_all_items() {
        let (download, downloads, download_server) =
            mock_upstream(vec![(200, "image/png", vec![0; 100]); 2]).await;
        let url = format!("{}/image", download.base_url);
        let (target, _, server) = mock_upstream(vec![(
            200,
            "application/json",
            serde_json::to_vec(&json!({"data": [{"url": url}, {"url": url}]})).unwrap(),
        )])
        .await;
        let response = forward_capped(
            &target.base_url,
            &target.api_key,
            "POST",
            "/images/generations",
            Some(br#"{"model":"image-model","response_format":"b64_json"}"#.to_vec()),
            None,
            TIMEOUT,
            256,
        )
        .await
        .unwrap();
        assert_eq!(response.status, 502);
        assert_eq!(json_body(&response)["error"]["code"], "response_too_large");
        server.await.unwrap();
        let _ = download_server.await;
        assert_eq!(downloads.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn embeddings_and_moderations_tunnel_rewrite_only_model_and_preserve_response() {
        let _authz_guard = crate::authz::TEST_LOCK.lock().await;
        for (path, model, input, expected, status, bytes) in [
            (
                "/embeddings", "embed-model",
                br#"{"model":"embed-model","input":["one","two"],"dimensions":4,"encoding_format":"float"}"#.as_slice(),
                br#"{"model":"upstream-model","input":["one","two"],"dimensions":4,"encoding_format":"float"}"#.as_slice(),
                200, br#"{ "data": [{"embedding":[0.5]}], "usage":{"total_tokens":2} }"#.as_slice(),
            ),
            (
                "/moderations", "moderation-model",
                br#"{"model":"moderation-model","input":"hello","user":"test-user"}"#.as_slice(),
                br#"{"model":"upstream-model","input":"hello","user":"test-user"}"#.as_slice(),
                200, br#"{ "results":[{"flagged":false}] }"#.as_slice(),
            ),
            (
                "/moderations", "moderation-model",
                br#"{"model":"moderation-model","input":"hello","user":"test-user"}"#.as_slice(),
                br#"{"model":"upstream-model","input":"hello","user":"test-user"}"#.as_slice(),
                422, br#"{ "error":{"message":"fixture rejection"} }"#.as_slice(),
            ),
        ] {
            let (mut target, recorded, server) = mock_upstream(vec![(status, "application/json", bytes.to_vec())]).await;
            target.model = "upstream-model".into();
            let (send, sent) = capture();
            let provider = TunnelProvider::new(send, Arc::new(move |resolved_path, body| {
                assert_eq!(resolved_path, path);
                assert_eq!(body["model"], model);
                Ok(Some(target.clone()))
            }));
            provider.handle_message("peer", request("r", 0, true, chunks(input).remove(0), Some(path))).await;
            server.await.unwrap();
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].0, "peer");
            let ProtocolMessage::OaiResponse { data, status: actual, content_type, .. } = &sent[0].1 else { panic!("expected tunnel response") };
            assert_eq!(*actual, Some(status));
            assert_eq!(content_type.as_deref(), Some("application/json"));
            assert_eq!(base64::engine::general_purpose::STANDARD.decode(data).unwrap(), bytes);
            let calls = recorded.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert!(calls[0].0.starts_with(&format!("POST /v1{path} ")));
            assert_eq!(calls[0].1, expected);
            assert!(provider.bindings.lock().unwrap().0.is_empty());
        }
    }

    #[tokio::test]
    async fn moderation_requires_model_and_new_routes_reject_wrong_methods() {
        let (send, _) = capture();
        let provider = TunnelProvider::new(send, Arc::new(|_, _| panic!("must not resolve")));
        for body in [
            br#"{}"#.as_slice(),
            br#"{"model":""}"#.as_slice(),
            br#"{"model":null}"#.as_slice(),
        ] {
            let response = provider
                .dispatch("peer", "POST", "/moderations", "application/json", body)
                .await
                .unwrap();
            assert_eq!(response.status, 400);
            assert_eq!(response.body, missing_model().body);
        }
        for path in ["/embeddings", "/moderations"] {
            assert_eq!(
                provider
                    .dispatch("peer", "GET", path, "application/json", b"")
                    .await
                    .err()
                    .unwrap()
                    .to_string(),
                "request_rejected"
            );
            assert_eq!(
                provider
                    .dispatch(
                        "peer",
                        "POST",
                        &format!("{path}/unknown"),
                        "application/json",
                        b"{}"
                    )
                    .await
                    .err()
                    .unwrap()
                    .to_string(),
                "unsupported_path"
            );
        }
    }

    #[tokio::test]
    async fn legacy_embedding_tunnel_can_still_use_the_provider_default_model() {
        let (mut target, recorded, server) =
            mock_upstream(vec![(200, "application/json", b"{}".to_vec())]).await;
        target.model = "embed-model".into();
        let (send, _) = capture();
        let provider = TunnelProvider::new(
            send,
            Arc::new(move |_, body| {
                assert!(body.get("model").is_none());
                Ok(Some(target.clone()))
            }),
        );
        let response = provider
            .dispatch(
                "peer",
                "POST",
                "/embeddings",
                "application/json",
                br#"{"input":"one"}"#,
            )
            .await
            .unwrap();
        assert_eq!(response.status, 200);
        server.await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&recorded.lock().unwrap()[0].1).unwrap(),
            json!({"model":"embed-model","input":"one"})
        );
    }

    #[tokio::test]
    async fn image_posts_retry_without_rejected_response_format() {
        let error = br#"{"error":{"message":"Unknown parameter: 'response_format'.","type":"invalid_request_error","param":"response_format"}}"#;
        let success = br#"{"data":[{"b64_json":"YWJj"}]}"#;
        for (path, status, error) in [
            ("/images/generations", 400, error.as_slice()),
            (
                "/images/edits",
                422,
                b"Unsupported RESPONSE_FORMAT".as_slice(),
            ),
        ] {
            let (mut target, recorded, server) = mock_upstream(vec![
                (status, "application/json", error.to_vec()),
                (200, "application/json", success.to_vec()),
            ])
            .await;
            target.model = "image-model".into();
            let (send, _) = capture();
            let provider =
                TunnelProvider::new(send, Arc::new(move |_, _| Ok(Some(target.clone()))));
            let raw = br#"{"model":"shared-image-model","prompt":"hello","n":2,"response_format":"b64_json"}"#;
            let response = provider
                .dispatch("peer", "POST", path, "application/json", raw)
                .await
                .unwrap();
            assert_eq!(response.status, 200);
            assert_eq!(response.body, success);
            server.await.unwrap();
            let calls = recorded.lock().unwrap();
            assert_eq!(calls.len(), 2);
            for (headers, _) in calls.iter() {
                assert!(headers.starts_with(&format!("POST /v1{path} ")));
            }
            assert_eq!(
                serde_json::from_slice::<Value>(&calls[0].1).unwrap(),
                json!({"model":"image-model","prompt":"hello","n":2,"response_format":"b64_json"})
            );
            assert_eq!(
                serde_json::from_slice::<Value>(&calls[1].1).unwrap(),
                json!({"model":"image-model","prompt":"hello","n":2})
            );
        }
    }

    #[tokio::test]
    async fn image_format_retry_is_bounded_and_skips_other_errors() {
        let hint = br#"{"model":"image-model","response_format":"b64_json"}"#;
        let no_hint = br#"{"model":"image-model"}"#;
        let rejection = b"Unknown parameter: response_format";
        for (path, raw, status, error, attempts) in [
            (
                "/images/generations",
                hint.as_slice(),
                400,
                rejection.as_slice(),
                2,
            ),
            (
                "/images/generations",
                no_hint.as_slice(),
                400,
                rejection.as_slice(),
                1,
            ),
            (
                "/images/generations",
                hint.as_slice(),
                400,
                b"Invalid prompt".as_slice(),
                1,
            ),
            (
                "/images/generations",
                hint.as_slice(),
                500,
                rejection.as_slice(),
                1,
            ),
            (
                "/chat/completions",
                hint.as_slice(),
                400,
                rejection.as_slice(),
                1,
            ),
        ] {
            let (target, recorded, server) =
                mock_upstream(vec![(status, "text/plain", error.to_vec()); attempts]).await;
            let response = forward_capped(
                &target.base_url,
                &target.api_key,
                "POST",
                path,
                Some(raw.to_vec()),
                None,
                TIMEOUT,
                MAX_IMAGE_RESPONSE_BYTES,
            )
            .await
            .unwrap();
            assert_eq!(response.status, status);
            assert_eq!(response.body, error);
            let calls = recorded.lock().unwrap();
            assert_eq!(calls.len(), attempts);
            assert_eq!(calls[0].1, raw);
            if attempts == 2 {
                assert_eq!(calls[1].1, no_hint);
            }
            drop(calls);
            server.await.unwrap();
        }
    }

    #[test]
    fn media_job_paths_queries_and_deadlines() {
        for (family, _) in media_kinds() {
            let path = format!("{family}/job_1-A/content");
            for query in ["variant=preview&range=0-9", "range=0-9&variant=preview"] {
                assert_eq!(
                    split_range(&format!("{path}?{query}")).unwrap(),
                    (format!("{path}?variant=preview"), Some((0, 9)))
                );
            }
            for query in [
                "",
                "variant=",
                "variant=ABC",
                "variant=a-b",
                "variant=x&variant=y",
                "range=1-0",
                "range=0-1&range=2-3",
                "range=0-8388608",
                "x=y",
                "variant=x&",
                "variant=%61",
            ] {
                assert!(split_range(&format!("{path}?{query}")).is_err(), "{query}");
            }
            assert!(split_range(&format!("{family}?variant=x")).is_err());
            assert!(split_range(&format!("{family}/job?range=0-9")).is_err());
            for id in ["", "a.b", "a/b", "a%2Fb", "..", "あ"] {
                assert!(!media_job_allowed("GET", &format!("{family}/{id}")));
            }
            assert!(valid_media_id(&"x".repeat(128)));
            assert!(!valid_media_id(&"x".repeat(129)));
            assert!(media_job_allowed("GET", &format!("{family}/content")));
            assert!(!media_job_allowed("DELETE", &path));
            assert_eq!(
                relay_deadline("POST", family, &Value::Null),
                MEDIA_SUBMIT_TIMEOUT
            );
            assert_eq!(relay_deadline("GET", &path, &Value::Null), CONTENT_TIMEOUT);
            assert_eq!(relay_deadline("GET", family, &Value::Null), TIMEOUT);
        }
    }

    #[tokio::test]
    async fn media_jobs_are_family_and_peer_bound() {
        let reply = |status, body: Value| {
            (
                status,
                "application/json",
                serde_json::to_vec(&body).unwrap(),
            )
        };
        let job = json!({"id":"shared-id","status":"completed","created_at":3,"url":"unchanged"});
        let other = json!({"id":"other-id","status":"completed","created":9});
        let mut replies = Vec::new();
        for _ in media_kinds() {
            replies.extend([
                reply(201, job.clone()),
                reply(202, other.clone()),
                reply(200, job.clone()),
                (206, "application/octet-stream", b"abc".to_vec()),
                reply(200, json!({"object":"list","data":[other, job, job]})),
                (204, "application/json", Vec::new()),
            ]);
        }
        let (mut target, calls, server) = mock_upstream(replies).await;
        target.model = "media-model".into();
        let (send, _) = capture();
        let provider = TunnelProvider::new(send, Arc::new(move |_, _| Ok(Some(target.clone()))));
        for (i, (family, _)) in media_kinds().enumerate() {
            let (owner, stranger) = if i == 0 { ("a", "b") } else { ("b", "a") };
            let body = format!(
                r#"{{"model":"{}-model","prompt":"hello"}}"#,
                if i == 0 { "video" } else { "music" }
            );
            for (peer, id) in [(owner, "shared-id"), (stranger, "other-id")] {
                let response = provider
                    .dispatch(peer, "POST", family, "application/json", body.as_bytes())
                    .await
                    .unwrap();
                assert_eq!(json_body(&response)["id"], id);
            }
            if i == 1 {
                let mut bindings = provider.bindings.lock().unwrap();
                assert!(bindings.target("/videos/other-id", "b").is_some());
                assert!(bindings.target("/music/other-id", "a").is_some());
                assert!(bindings.target("/videos/other-id", "a").is_none());
                assert!(bindings.target("/music/other-id", "b").is_none());
            }
            let path = format!("{family}/shared-id");
            for (method, path) in [
                ("GET", path.clone()),
                ("DELETE", path.clone()),
                ("GET", format!("{path}/content?variant=preview&range=0-2")),
                ("GET", format!("{family}/bad.id")),
                ("DELETE", format!("{path}/content")),
            ] {
                let response = provider
                    .dispatch(stranger, method, &path, "", b"")
                    .await
                    .unwrap();
                assert_eq!(response.status, 404);
                assert_eq!(json_body(&response)["error"]["message"], "job not found");
            }
            assert!(
                provider
                    .dispatch(
                        owner,
                        "GET",
                        &format!("{path}/content?variant=BAD"),
                        "",
                        b""
                    )
                    .await
                    .is_err()
            );
            let response = provider
                .dispatch(owner, "GET", &path, "", b"")
                .await
                .unwrap();
            assert_eq!(json_body(&response), job);
            let response = provider
                .dispatch(
                    owner,
                    "GET",
                    &format!("{path}/content?range=0-2&variant=preview"),
                    "",
                    b"",
                )
                .await
                .unwrap();
            assert_eq!(response.status, 206);
            assert_eq!(response.body, b"abc");
            let list = provider
                .dispatch(owner, "GET", family, "", b"")
                .await
                .unwrap();
            assert_eq!(json_body(&list)["data"], json!([job]));
            assert_eq!(
                provider
                    .dispatch(owner, "DELETE", &path, "", b"")
                    .await
                    .unwrap()
                    .status,
                204
            );
            assert_eq!(
                provider
                    .dispatch(owner, "GET", &path, "", b"")
                    .await
                    .unwrap()
                    .status,
                404
            );
        }
        server.await.unwrap();
        let calls = calls.lock().unwrap();
        for (i, (family, _)) in media_kinds().enumerate() {
            assert_eq!(
                serde_json::from_slice::<Value>(&calls[i * 6].1).unwrap()["model"],
                "media-model"
            );
            let headers = &calls[i * 6 + 3].0;
            assert!(headers.starts_with(&format!(
                "GET /v1{family}/shared-id/content?variant=preview "
            )));
            assert!(
                headers
                    .to_ascii_lowercase()
                    .contains("range: bytes=0-2\r\n")
            );
        }
    }

    #[tokio::test]
    async fn generation_jobs_bind_to_sender_forward_ranges_filter_lists_and_unbind() {
        let reply = |status, body: Value| {
            (
                status,
                "application/json",
                serde_json::to_vec(&body).unwrap(),
            )
        };
        let (target, recorded, server) = mock_upstream(vec![
            reply(202, fixture_job(JOB_A, 10)),
            reply(200, fixture_job(JOB_B, 30)),
            reply(202, fixture_job(JOB_C, 20)),
            reply(200, fixture_job(JOB_A, 10)),
            (206, "model/gltf-binary", b"0123456789".to_vec()),
            reply(200, json!({"object":"list", "data":[fixture_job(JOB_B, 30),
                fixture_job(JOB_A, 10), fixture_job(JOB_C, 20), fixture_job("gen3d_ffffffffffffffffffffffffffffffff", 40)]})),
            (204, "application/json", Vec::new()),
            reply(404, json!({"error":{"message":"gone"}})),
        ]).await;
        let (send, _) = capture();
        let resolved = Arc::new(Mutex::new(Vec::new()));
        let copy = resolved.clone();
        let provider = TunnelProvider::new(
            send,
            Arc::new(move |path, body| {
                assert_eq!(path, "/3d/generations");
                copy.lock().unwrap().push(body.clone());
                Ok(Some(target.clone()))
            }),
        );
        for (peer, body, id) in [
            (
                "a",
                br#"{"model":"3d-model","temperature":0.7,"parameters":{"z":1,"a":2}}"#.as_slice(),
                JOB_A,
            ),
            (
                "b",
                br#"{"model":"3d-model","background":true}"#.as_slice(),
                JOB_B,
            ),
            (
                "a",
                br#"{"model":"3d-model","image":"data:image/png;base64,AA=="}"#.as_slice(),
                JOB_C,
            ),
        ] {
            let response = provider
                .dispatch(peer, "POST", "/3d/generations", "application/json", body)
                .await
                .unwrap();
            assert_eq!(
                json_body(&response)["data"][0]["url"],
                format!("/3d/generations/{id}/content")
            );
        }
        assert!(
            resolved
                .lock()
                .unwrap()
                .iter()
                .all(|v| v["model"] == "3d-model")
        );
        let path = format!("/3d/generations/{JOB_A}");
        for peer in ["b", "attacker"] {
            let response = provider
                .dispatch(peer, "GET", &path, "", b"")
                .await
                .unwrap();
            assert_eq!(response.status, 404);
            assert_eq!(json_body(&response)["error"]["code"], "not_found");
        }
        assert_eq!(recorded.lock().unwrap().len(), 3);
        provider.drop_peer("a");
        let response = provider.dispatch("a", "GET", &path, "", b"").await.unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(
            json_body(&response)["data"][0]["url"],
            format!("{path}/content")
        );
        let response = provider
            .dispatch("a", "GET", &format!("{path}/content?range=0-9"), "", b"")
            .await
            .unwrap();
        assert_eq!(response.status, 206);
        assert_eq!(response.content_type, "model/gltf-binary");
        assert_eq!(response.body, b"0123456789");
        let response = provider
            .dispatch("a", "GET", "/3d/generations", "", b"")
            .await
            .unwrap();
        let list = json_body(&response);
        assert_eq!(list["data"].as_array().unwrap().len(), 2);
        assert_eq!(list["data"][0]["id"], JOB_C);
        assert_eq!(list["data"][1]["id"], JOB_A);
        assert_eq!(
            list["data"][0]["data"][0]["url"],
            format!("/3d/generations/{JOB_C}/content")
        );
        assert_eq!(
            provider
                .dispatch("a", "DELETE", &path, "", b"ignored")
                .await
                .unwrap()
                .status,
            204
        );
        assert_eq!(
            provider
                .dispatch("a", "GET", &path, "", b"")
                .await
                .unwrap()
                .status,
            404
        );
        assert_eq!(
            provider
                .dispatch("a", "GET", &format!("/3d/generations/{JOB_C}"), "", b"")
                .await
                .unwrap()
                .status,
            404
        );
        let empty = provider
            .dispatch("a", "GET", "/3d/generations", "", b"")
            .await
            .unwrap();
        assert_eq!(json_body(&empty), json!({"object":"list", "data":[]}));
        server.await.unwrap();
        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 8);
        for (_, body) in &requests[..3] {
            assert_eq!(
                serde_json::from_slice::<Value>(body).unwrap()["model"],
                "served-3d"
            );
        }
        let first = String::from_utf8_lossy(&requests[0].1);
        assert!(first.contains(r#""temperature":0.7"#));
        assert!(first.contains(r#""parameters":{"z":1,"a":2}"#));
        assert!(
            requests[4]
                .0
                .starts_with(&format!("GET /v1{path}/content HTTP/1.1"))
        );
        assert!(
            requests[4]
                .0
                .to_ascii_lowercase()
                .contains("range: bytes=0-9\r\n")
        );
        assert!(
            requests[6]
                .0
                .starts_with(&format!("DELETE /v1{path} HTTP/1.1"))
        );
        assert!(requests[6].1.is_empty());
    }

    #[tokio::test]
    async fn generation_lists_merge_distinct_targets_and_skip_failures() {
        let (target_a, calls_a, server_a) = mock_upstream(vec![(200, "application/json", serde_json::to_vec(
            &json!({"object":"list", "data":[fixture_job(JOB_A, 1), fixture_job(JOB_A, 1), fixture_job(JOB_B, 2)]})
        ).unwrap())]).await;
        let (target_b, calls_b, server_b) = mock_upstream(vec![(
            200,
            "application/json",
            serde_json::to_vec(&json!({"object":"list", "data":[fixture_job(JOB_B, 2)]})).unwrap(),
        )])
        .await;
        let (target_c, _, server_c) =
            mock_upstream(vec![(503, "application/json", b"{}".to_vec())]).await;
        let (target_d, _, server_d) =
            mock_upstream(vec![(200, "text/plain", b"not JSON".to_vec())]).await;
        let (send, _) = capture();
        let provider =
            TunnelProvider::new(send, Arc::new(|_, _| panic!("list must use bound targets")));
        {
            let mut bindings = provider.bindings.lock().unwrap();
            bindings.bind(JOB_A.into(), "a", target_a.clone());
            // Different models at the same upstream still require only one list call.
            let mut another_model = target_a;
            another_model.model = "another-model".into();
            bindings.bind(
                "gen3d_11111111111111111111111111111111".into(),
                "a",
                another_model,
            );
            bindings.bind(JOB_B.into(), "a", target_b);
            bindings.bind(JOB_C.into(), "a", target_c);
            bindings.bind(
                "gen3d_22222222222222222222222222222222".into(),
                "a",
                target_d,
            );
        }
        let response = provider
            .dispatch("a", "GET", "/3d/generations", "", b"")
            .await
            .unwrap();
        let body = json_body(&response);
        assert_eq!(body["data"].as_array().unwrap().len(), 2);
        assert_eq!(body["data"][0]["id"], JOB_B);
        assert_eq!(body["data"][1]["id"], JOB_A);
        for server in [server_a, server_b, server_c, server_d] {
            server.await.unwrap();
        }
        assert_eq!(calls_a.lock().unwrap().len(), 1);
        assert_eq!(calls_b.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn generation_validation_rejects_methods_bodies_and_unknown_jobs() {
        let (send, _) = capture();
        let provider =
            TunnelProvider::new(send, Arc::new(|_, _| panic!("invalid request resolved")));
        for (method, path, content_type, body) in [
            ("DELETE", "/3d/generations".to_string(), "", b"".as_slice()),
            (
                "POST",
                format!("/3d/generations/{JOB_A}"),
                "application/json",
                b"{}".as_slice(),
            ),
            (
                "DELETE",
                format!("/3d/generations/{JOB_A}/content"),
                "",
                b"".as_slice(),
            ),
            (
                "POST",
                "/3d/generations".to_string(),
                "application/json",
                b"[]".as_slice(),
            ),
            (
                "POST",
                "/3d/generations".to_string(),
                "application/json",
                b"null".as_slice(),
            ),
            (
                "POST",
                "/3d/generations".to_string(),
                "application/json",
                b"".as_slice(),
            ),
            (
                "POST",
                "/3d/generations".to_string(),
                "text/plain",
                b"{}".as_slice(),
            ),
        ] {
            let error = provider
                .dispatch("a", method, &path, content_type, body)
                .await
                .err()
                .unwrap();
            assert_eq!(error.to_string(), "request_rejected");
        }
        for path in [
            format!("/3d/generations/{JOB_A}"),
            "/3d/generations/invalid".into(),
        ] {
            assert_eq!(
                provider
                    .dispatch("a", "GET", &path, "", b"")
                    .await
                    .unwrap()
                    .status,
                404
            );
        }
        assert_eq!(
            provider
                .dispatch("a", "GET", "/admin", "", b"")
                .await
                .err()
                .unwrap()
                .to_string(),
            "unsupported_path"
        );
    }

    #[test]
    fn job_bindings_are_bounded_expire_and_cannot_change_owner() {
        let target = ResolvedModel {
            base_url: "http://localhost:8087/v1".into(),
            api_key: String::new(),
            model: "3d-model".into(),
            reasoning_effort: None,
            voice: None,
            lang_voices: HashMap::new(),
        };
        let mut bindings = JobBindings::default();
        for n in 0..MAX_JOBS_PER_PEER {
            bindings.bind(format!("gen3d_{n:032x}"), "a", target.clone());
        }
        let oldest = "gen3d_00000000000000000000000000000000";
        bindings.0.get_mut(oldest).unwrap().at = Instant::now() - Duration::from_secs(10);
        bindings.bind(JOB_A.into(), "a", target.clone());
        assert_eq!(bindings.0.len(), MAX_JOBS_PER_PEER);
        assert!(!bindings.0.contains_key(oldest));
        bindings.bind(JOB_A.into(), "attacker", target.clone());
        assert!(bindings.target(JOB_A, "attacker").is_none());
        assert!(bindings.target(JOB_A, "a").is_some());
        bindings.remove(JOB_A, "attacker");
        assert!(bindings.target(JOB_A, "a").is_some());
        bindings.prune_at(Instant::now() + JOB_TTL);
        assert!(bindings.target(JOB_A, "a").is_none());
        bindings.0.clear();
        for n in 0..MAX_JOB_BINDINGS {
            bindings.bind(
                format!("gen3d_{n:032x}"),
                &format!("peer{n}"),
                target.clone(),
            );
        }
        bindings.0.get_mut(oldest).unwrap().at = Instant::now() - Duration::from_secs(10);
        bindings.bind(JOB_B.into(), "new", target);
        assert_eq!(bindings.0.len(), MAX_JOB_BINDINGS);
        assert!(!bindings.0.contains_key(oldest));
    }

    #[tokio::test]
    async fn consumer_explicit_methods_only_put_metadata_on_seq_zero() {
        for method in ["GET", "POST", "DELETE"] {
            let (send, sent) = capture();
            let consumer = TunnelConsumer::new(send);
            let copy = consumer.clone();
            let body = vec![b'x'; CHUNK_SIZE];
            let expected = if method == "POST" {
                body.clone()
            } else {
                Vec::new()
            };
            let path = format!("/3d/generations/{JOB_A}/content?range=0-9");
            let requested_path = path.clone();
            let task = tokio::spawn(async move {
                copy.request_method(
                    "provider",
                    method,
                    &requested_path,
                    &body,
                    GEN3D_SYNC_TIMEOUT * 2,
                )
                .await
            });
            let count = chunks(&expected).len();
            let messages = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if sent.lock().unwrap().len() == count {
                        break sent.lock().unwrap().clone();
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let mut encoded = String::new();
            let mut request_id = String::new();
            for (n, (peer, message)) in messages.into_iter().enumerate() {
                let ProtocolMessage::OaiRequest {
                    id,
                    seq,
                    last,
                    data,
                    path: p,
                    method: m,
                    content_type,
                } = message
                else {
                    panic!("request");
                };
                assert_eq!(peer, "provider");
                assert_eq!(seq, n as u64);
                assert_eq!(last, n + 1 == count);
                assert_eq!(m.as_deref(), (n == 0).then_some(method));
                assert_eq!(p.as_deref(), (n == 0).then_some(path.as_str()));
                assert_eq!(
                    content_type.as_deref(),
                    (n == 0).then_some("application/json")
                );
                request_id = id;
                encoded.push_str(&data);
            }
            assert_eq!(
                base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .unwrap(),
                expected
            );
            consumer.handle_message(
                "provider",
                &ProtocolMessage::OaiResponse {
                    id: request_id,
                    seq: 0,
                    last: true,
                    data: String::new(),
                    status: Some(204),
                    content_type: None,
                },
            );
            assert_eq!(task.await.unwrap().unwrap().status, 204);
            assert!(consumer.pending.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn consumer_accepts_synchronous_response_burst_before_polling() {
        let (send, sent) = capture();
        let consumer = TunnelConsumer::new(send);
        let copy = consumer.clone();
        let task = tokio::spawn(async move {
            copy.request_method("provider", "GET", "/models", b"", CONTENT_TIMEOUT)
                .await
        });
        let id = loop {
            if let Some((_, ProtocolMessage::OaiRequest { id, .. })) = sent.lock().unwrap().first()
            {
                break id.clone();
            }
            tokio::task::yield_now().await;
        };
        let body = vec![b'x'; 200 * CHUNK_SIZE / 4 * 3 - 1];
        let parts = chunks(&body);
        assert_eq!(parts.len(), 200);
        // This current-thread test does not yield until the entire burst is queued.
        for (seq, data) in parts.into_iter().enumerate() {
            consumer.handle_message(
                "provider",
                &ProtocolMessage::OaiResponse {
                    id: id.clone(),
                    seq: seq as u64,
                    last: seq == 199,
                    data,
                    status: (seq == 0).then_some(206),
                    content_type: (seq == 0).then(|| "model/gltf-binary".into()),
                },
            );
        }
        let response = task.await.unwrap().unwrap();
        assert_eq!(response.body, body);
        assert_eq!(response.status, 206);
        assert_eq!(response.content_type, "model/gltf-binary");
        assert!(consumer.pending.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn consumer_idle_timeout_starts_after_first_response_and_resets_on_chunks() {
        let (send, sent) = capture();
        let consumer = TunnelConsumer::new(send);
        let copy = consumer.clone();
        let started = tokio::time::Instant::now();
        let task = tokio::spawn(async move {
            copy.request_method(
                "provider",
                "POST",
                "/3d/generations",
                b"{}",
                GEN3D_SYNC_TIMEOUT,
            )
            .await
        });
        let id = loop {
            if let Some((_, ProtocolMessage::OaiRequest { id, .. })) = sent.lock().unwrap().first()
            {
                break id.clone();
            }
            tokio::task::yield_now().await;
        };
        tokio::task::yield_now().await;
        tokio::time::advance(RESPONSE_IDLE_TIMEOUT * 2).await;
        tokio::task::yield_now().await;
        assert!(!task.is_finished());

        for seq in 0..2 {
            consumer.handle_message(
                "provider",
                &ProtocolMessage::OaiResponse {
                    id: id.clone(),
                    seq,
                    last: false,
                    data: "eHh4".into(),
                    status: None,
                    content_type: None,
                },
            );
            tokio::task::yield_now().await;
            tokio::time::advance(Duration::from_secs(20)).await;
            tokio::task::yield_now().await;
            assert!(!task.is_finished());
        }
        tokio::time::advance(Duration::from_secs(11)).await;
        let error = task.await.unwrap().err().unwrap();
        assert_eq!(error.to_string(), "OAI response stalled");
        assert!(started.elapsed() < CONTENT_TIMEOUT);
        assert!(consumer.pending.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn consumer_explicit_deadline_allows_long_waits_and_caps_at_sync_limit() {
        let (send, sent) = capture();
        let consumer = TunnelConsumer::new(send);
        let copy = consumer.clone();
        let task = tokio::spawn(async move {
            copy.request_method(
                "provider",
                "POST",
                "/3d/generations",
                b"{}",
                GEN3D_SYNC_TIMEOUT * 2,
            )
            .await
        });
        while sent.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(TIMEOUT + Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        tokio::time::advance(GEN3D_SYNC_TIMEOUT - TIMEOUT).await;
        assert!(task.await.unwrap().is_err());
        assert!(consumer.pending.lock().unwrap().is_empty());

        sent.lock().unwrap().clear();
        let copy = consumer.clone();
        let task = tokio::spawn(async move {
            copy.request("provider", "/chat/completions", b"{}", GEN3D_SYNC_TIMEOUT)
                .await
        });
        while sent.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(TIMEOUT + Duration::from_secs(1)).await;
        assert!(task.await.unwrap().is_err());
        assert!(consumer.pending.lock().unwrap().is_empty());
    }

    #[test]
    fn mistai_chunk_fixture_matches_bytes_padding_and_empty_body() {
        let fixture: Value =
            serde_json::from_str(include_str!("fixtures/mistai-oai-chunks.json")).unwrap();
        let body = fixture["body"].as_str().unwrap();
        let expected: Vec<_> = fixture["request"]
            .as_array()
            .unwrap()
            .iter()
            .map(|msg| msg["data"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(chunks(body.as_bytes()), expected);
        assert_eq!(chunks(b""), vec![""]);
        assert_eq!(chunks(b"x"), vec!["eA=="]);
        let mut assembly = Assembly::default();
        // Reliable channel order is usual, but reassembly also accepts a last
        // chunk arriving early and ignores duplicate chunks, like mistai.
        for value in fixture["request"].as_array().unwrap().iter().rev() {
            let msg = protocol::decode(&serde_json::to_vec(value).unwrap()).unwrap();
            let ProtocolMessage::OaiRequest {
                seq, last, data, ..
            } = msg
            else {
                panic!("request");
            };
            assembly.push(seq, last, data.clone()).unwrap();
            assert!(!assembly.push(seq, last, data).unwrap());
        }
        assert_eq!(assembly.decode().unwrap(), body.as_bytes());
        let response = ProtocolMessage::OaiResponse {
            id: "fixture".into(),
            seq: 0,
            last: false,
            data: expected[0].clone(),
            status: Some(201),
            content_type: Some("application/json".into()),
        };
        let json: Value = serde_json::from_slice(&protocol::encode(&response)).unwrap();
        assert_eq!(json["contentType"], "application/json");
        assert!(json.get("content_type").is_none());
        assert_eq!(
            protocol::decode(&protocol::encode(&response)),
            Some(response)
        );
    }

    #[test]
    fn assembly_caps_chunks_sequences_and_total_body() {
        let mut assembly = Assembly::default();
        assert!(assembly.push(MAX_SEQ + 1, true, "".into()).is_err());
        assert!(assembly.push(0, false, "x".repeat(CHUNK_SIZE + 1)).is_err());
        assembly.chars = MAX_BASE64_CHARS;
        assert!(assembly.push(0, false, "x".into()).is_err());
        let mut assembly = Assembly::default();
        assert!(!assembly.push(1, true, "AA==".into()).unwrap());
        assert!(assembly.push(2, false, "".into()).is_err());
    }

    #[tokio::test]
    async fn request_buffers_are_peer_bound_capped_expired_and_removed_on_disconnect() {
        let _authz_guard = crate::authz::TEST_LOCK.lock().await;
        let (send, sent) = capture();
        let provider = TunnelProvider::new(send, Arc::new(|_, _| Ok(None)));
        for peer in ["a", "b"] {
            provider
                .handle_message(
                    peer,
                    request("same", 0, false, "eA==".into(), Some("/models")),
                )
                .await;
        }
        assert_eq!(provider.pending.lock().unwrap().len(), 2);
        provider.drop_peer("b");
        assert_eq!(provider.pending.lock().unwrap().len(), 1);
        for n in 0..MAX_PER_PEER {
            provider
                .handle_message(
                    "a",
                    request(&format!("r{n}"), 0, false, "".into(), Some("/models")),
                )
                .await;
        }
        assert_eq!(provider.pending.lock().unwrap().len(), MAX_PER_PEER);
        assert!(
            matches!(&sent.lock().unwrap().last().unwrap().1, ProtocolMessage::OaiError { code: Some(code), .. } if code == "request_rejected")
        );
        for (at, _) in provider.pending.lock().unwrap().values_mut() {
            *at = Instant::now() - TIMEOUT - Duration::from_secs(1);
        }
        provider
            .handle_message("c", request("new", 0, false, "".into(), None))
            .await;
        assert_eq!(provider.pending.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn unsupported_path_and_unshared_model_keep_mistai_error_codes() {
        let _authz_guard = crate::authz::TEST_LOCK.lock().await;
        let (send, sent) = capture();
        let provider = TunnelProvider::new(send, Arc::new(|_, _| bail!("model_not_shared")));
        provider
            .handle_message("peer", request("path", 0, true, "".into(), Some("/admin")))
            .await;
        provider
            .handle_message(
                "peer",
                request(
                    "model",
                    0,
                    true,
                    chunks(br#"{"model":"unshared"}"#).remove(0),
                    Some("/chat/completions"),
                ),
            )
            .await;
        let sent = sent.lock().unwrap();
        assert!(
            matches!(&sent[0].1, ProtocolMessage::OaiError { code: Some(code), .. } if code == "unsupported_path")
        );
        assert!(
            matches!(&sent[1].1, ProtocolMessage::OaiError { code: Some(code), .. } if code == "model_not_shared")
        );
    }

    #[tokio::test]
    async fn tunnel_forwards_resolved_key_image_effort_temperature_and_http_status() {
        let _authz_guard = crate::authz::TEST_LOCK.lock().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let header_end = loop {
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0);
                raw.extend_from_slice(&buf[..n]);
                if let Some(end) = raw.windows(4).position(|s| s == b"\r\n\r\n") {
                    break end + 4;
                }
            };
            let headers = String::from_utf8(raw[..header_end].to_vec()).unwrap();
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|s| s.trim().parse().unwrap())
                })
                .unwrap();
            while raw.len() < header_end + length {
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0);
                raw.extend_from_slice(&buf[..n]);
            }
            let body = br#"{"error":{"message":"fixture failure"}}"#;
            socket.write_all(format!("HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
            (
                headers,
                serde_json::from_slice::<Value>(&raw[header_end..]).unwrap(),
            )
        });
        let (send, sent) = capture();
        let provider = TunnelProvider::new(
            send,
            Arc::new(move |_, _| {
                Ok(Some(ResolvedModel {
                    base_url: format!("http://{addr}/v1"),
                    api_key: "provider-secret".into(),
                    model: "resolved".into(),
                    reasoning_effort: None,
                    voice: None,
                    lang_voices: HashMap::new(),
                }))
            }),
        );
        let body = json!({"model":"raw","reasoning_effort":"future-effort","temperature":0.8,"stream":true,
            "messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}]}]});
        provider
            .handle_message(
                "consumer",
                request(
                    "r",
                    0,
                    true,
                    chunks(&serde_json::to_vec(&body).unwrap()).remove(0),
                    Some("/chat/completions"),
                ),
            )
            .await;
        let (headers, upstream) = server.await.unwrap();
        assert!(headers.starts_with("POST /v1/chat/completions "));
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("authorization: bearer provider-secret")
        );
        assert_eq!(upstream["model"], "resolved");
        assert_eq!(upstream["reasoning_effort"], "future-effort");
        assert_eq!(upstream["messages"], body["messages"]);
        assert_eq!(upstream["stream"], true);
        assert_eq!(upstream["temperature"], 0.8);
        assert!(
            matches!(&sent.lock().unwrap()[0], (peer, ProtocolMessage::OaiResponse { status: Some(429), content_type: Some(ct), last: true, .. }) if peer == "consumer" && ct == "application/json")
        );
    }

    type SentMessages = Arc<Mutex<Vec<(String, ProtocolMessage)>>>;

    /// Lets spawned requests run, then returns the ids sent so far.
    async fn sent_ids(sent: &SentMessages) -> Vec<String> {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        sent.lock()
            .unwrap()
            .iter()
            .map(|(_, message)| match message {
                ProtocolMessage::OaiRequest { id, .. } => id.clone(),
                _ => panic!("expected a request"),
            })
            .collect()
    }

    fn decide(
        consumer: &Arc<TunnelConsumer>,
        peer: &'static str,
    ) -> tokio::task::JoinHandle<Result<TunnelResponse>> {
        let consumer = consumer.clone();
        tokio::spawn(async move { consumer.request(peer, "/systemone", b"{}", TIMEOUT).await })
    }

    fn done(id: &str) -> ProtocolMessage {
        ProtocolMessage::OaiResponse {
            id: id.into(),
            seq: 0,
            last: true,
            data: String::new(),
            status: Some(200),
            content_type: None,
        }
    }

    fn refused(id: &str) -> ProtocolMessage {
        ProtocolMessage::OaiError {
            id: id.into(),
            message: TOO_MANY_REQUESTS.into(),
            code: Some("request_rejected".into()),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn consumer_queues_requests_beyond_the_providers_limit() {
        let (send, sent) = capture();
        let consumer = TunnelConsumer::new(send);
        let tasks: Vec<_> = (0..4).map(|_| decide(&consumer, "p")).collect();
        let ids = sent_ids(&sent).await;
        assert_eq!(ids.len(), MAX_REQUESTS_PER_PEER);
        // Another provider has its own slots.
        let other = decide(&consumer, "q");
        assert_eq!(sent_ids(&sent).await.len(), 3);
        consumer.handle_message("q", &done(&sent_ids(&sent).await[2]));
        other.await.unwrap().unwrap();
        consumer.handle_message("p", &done(&ids[0]));
        assert_eq!(sent_ids(&sent).await.len(), 4);
        consumer.handle_message("p", &done(&ids[1]));
        let ids = sent_ids(&sent).await;
        assert_eq!(ids.len(), 5);
        for id in &ids[3..] {
            consumer.handle_message("p", &done(id));
        }
        for task in tasks {
            assert_eq!(task.await.unwrap().unwrap().status, 200);
        }
        assert_eq!(consumer.pending_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn consumer_sends_a_refused_request_again_until_it_gives_up() {
        let (send, sent) = capture();
        let consumer = TunnelConsumer::new(send);
        let task = decide(&consumer, "p");
        let id = sent_ids(&sent).await[0].clone();
        consumer.handle_message("p", &refused(&id));
        tokio::time::sleep(Duration::from_millis(150)).await;
        let ids = sent_ids(&sent).await;
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        consumer.handle_message("p", &done(&ids[1]));
        assert_eq!(task.await.unwrap().unwrap().status, 200);

        let started = tokio::time::Instant::now();
        let task = decide(&consumer, "p");
        let mut seen = 2;
        while !task.is_finished() {
            for id in &sent_ids(&sent).await[seen..] {
                consumer.handle_message("p", &refused(id));
                seen += 1;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let err = task.await.unwrap().err().unwrap();
        assert!(err.is::<ProviderBusy>(), "{err:#}");
        assert!(started.elapsed() <= QUEUE_TIMEOUT && seen > 10);

        // Any other refusal is final.
        let task = decide(&consumer, "p");
        let id = sent_ids(&sent).await[seen].clone();
        consumer.handle_message(
            "p",
            &ProtocolMessage::OaiError {
                id,
                message: "model_not_shared".into(),
                code: Some("model_not_shared".into()),
            },
        );
        let err = task.await.unwrap().err().unwrap();
        assert!(!err.is::<ProviderBusy>() && err.to_string().contains("model_not_shared"));
    }

    #[tokio::test(start_paused = true)]
    async fn consumer_stops_waiting_when_time_runs_out_or_the_peer_leaves() {
        let (send, sent) = capture();
        let consumer = TunnelConsumer::new(send);
        let _running = [decide(&consumer, "p"), decide(&consumer, "p")];
        assert_eq!(sent_ids(&sent).await.len(), 2);
        let started = tokio::time::Instant::now();
        let err = decide(&consumer, "p").await.unwrap().err().unwrap();
        assert!(err.is::<ProviderBusy>());
        assert_eq!(started.elapsed().as_secs(), QUEUE_TIMEOUT.as_secs());

        let waiting = decide(&consumer, "p");
        assert_eq!(sent_ids(&sent).await.len(), 2);
        consumer.drop_peer("p");
        let err = waiting.await.unwrap().err().unwrap();
        assert!(!err.is::<ProviderBusy>());
        assert_eq!(sent_ids(&sent).await.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn raw_stream_keeps_its_slot_until_the_body_is_dropped() {
        let (send, sent) = capture();
        let consumer = TunnelConsumer::new(send);
        let mut bodies = Vec::new();
        for n in 0..MAX_REQUESTS_PER_PEER {
            let copy = consumer.clone();
            let task =
                tokio::spawn(async move { copy.request_chat("p", b"{}", true, TIMEOUT).await });
            let id = sent_ids(&sent).await[n].clone();
            let ProtocolMessage::OaiResponse {
                seq, content_type, ..
            } = done(&id)
            else {
                unreachable!()
            };
            consumer.handle_message(
                "p",
                &ProtocolMessage::OaiResponse {
                    id,
                    seq,
                    last: false,
                    data: "eA==".into(),
                    status: Some(200),
                    content_type,
                },
            );
            bodies.push(task.await.unwrap().unwrap().body);
        }
        let waiting = decide(&consumer, "p");
        assert_eq!(sent_ids(&sent).await.len(), 2);
        bodies.pop();
        let ids = sent_ids(&sent).await;
        assert_eq!(ids.len(), 3);
        consumer.handle_message("p", &done(&ids[2]));
        waiting.await.unwrap().unwrap();
    }

    fn image_body() -> Vec<u8> {
        json!({"model":"raw", "image":"x".repeat(CHUNK_SIZE * 20)})
            .to_string()
            .into_bytes()
    }

    fn hold_buffers(provider: &TunnelProvider, peer: &str) {
        let mut pending = provider.pending.lock().unwrap();
        for n in 0..MAX_PER_PEER {
            pending.insert(
                (peer.into(), format!("hold{n}")),
                (Instant::now(), Assembly::default()),
            );
        }
    }

    const METERED: &str = "0123456789abcdef";

    /// Requests charged to [`METERED`] since the last `test_reset`.
    fn charged_requests() -> u64 {
        let usage = crate::authz::test_command("authz.usage", json!({"service":"ai"})).unwrap();
        let account = format!("unverified:{METERED}");
        usage["ai"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["account"] == account)
            .map_or(0, |row| row["requests"].as_u64().unwrap())
    }

    fn refusals(sent: &SentMessages) -> usize {
        sent.lock()
            .unwrap()
            .iter()
            .filter(|(_, message)| matches!(message, ProtocolMessage::OaiError { .. }))
            .count()
    }

    #[tokio::test]
    async fn late_chunks_of_a_refused_request_leave_no_buffer_and_never_run() {
        let _authz_guard = crate::authz::TEST_LOCK.lock().await;
        crate::authz::test_reset();
        let (target, recorded, server) =
            mock_upstream(vec![(200, "application/json", b"{}".to_vec()); 2]).await;
        let (send, sent) = capture();
        let provider = TunnelProvider::new(send, Arc::new(move |_, _| Ok(Some(target.clone()))));
        let body = br#"{"model":"raw"}"#;
        let data = chunks(body).remove(0);
        let (head, tail) = data.split_at(8);
        let path = Some("/images/generations");
        // Handlers of one request run concurrently, so any chunk can be first.
        for (id, refused, late) in [("in-order", 0, 1), ("reversed", 1, 0)] {
            hold_buffers(&provider, "p");
            for seq in [refused, late] {
                let data = if seq == 0 { head } else { tail };
                provider
                    .handle_message("p", request(id, seq, seq == 1, data.into(), path))
                    .await;
                provider.pending.lock().unwrap().clear();
            }
            // Not even a complete copy may run: the consumer already retries.
            provider
                .handle_message("p", request(id, 0, true, data.clone(), path))
                .await;
            assert!(provider.pending.lock().unwrap().is_empty(), "{id}");
        }
        assert_eq!(sent.lock().unwrap().len(), 2);
        assert_eq!(refusals(&sent), 2);
        assert_eq!(charged_requests(), 0);

        // The total size cap can refuse a request whose first chunks were kept.
        provider
            .handle_message("p", request("big", 0, false, head.into(), path))
            .await;
        provider.pending.lock().unwrap().insert(
            (METERED.into(), "large".into()),
            (
                Instant::now(),
                Assembly {
                    chars: MAX_TOTAL_CHARS - head.len(),
                    ..Assembly::default()
                },
            ),
        );
        for seq in 1..4 {
            provider
                .handle_message("p", request("big", seq, false, "eHh4".into(), None))
                .await;
        }
        assert_eq!(refusals(&sent), 3);
        assert_eq!(provider.pending.lock().unwrap().len(), 1);
        provider.drop_peer(METERED);

        // So does a malformed one, and another peer's same id is unaffected.
        for seq in 0..3 {
            let data = "x".repeat(if seq == 0 { CHUNK_SIZE + 1 } else { 4 });
            provider
                .handle_message("p", request("bad", seq, false, data, path))
                .await;
        }
        assert_eq!(refusals(&sent), 4);
        assert!(provider.pending.lock().unwrap().is_empty());
        assert!(recorded.lock().unwrap().is_empty());
        provider
            .handle_message(METERED, request("in-order", 0, true, data, path))
            .await;
        assert_eq!(recorded.lock().unwrap().len(), 1);
        assert_eq!(charged_requests(), 1);
        server.abort();
        crate::authz::test_reset();
    }

    #[test]
    fn remembered_refusals_are_bounded_and_expire() {
        let mut refused = Refused::default();
        let now = Instant::now();
        let key = |peer: &str, n: usize| (peer.to_string(), n.to_string());
        for n in 0..=MAX_REFUSED_PER_PEER {
            refused.insert(key("p", n), now + Duration::from_millis(n as u64));
        }
        assert_eq!(refused.0.len(), MAX_REFUSED_PER_PEER);
        assert!(!refused.contains(&key("p", 0), now));
        assert!(refused.contains(&key("p", MAX_REFUSED_PER_PEER), now));
        for n in 0..MAX_REFUSED {
            refused.insert(key(&format!("q{n}"), n), now);
        }
        assert_eq!(refused.0.len(), MAX_REFUSED);
        let later = now + TIMEOUT + Duration::from_secs(1);
        assert!(!refused.contains(&key("q9", 9), later));
        refused.insert(key("r", 0), later);
        assert_eq!(refused.0.len(), 1);
    }

    #[tokio::test]
    async fn split_request_refused_while_busy_recovers_and_runs_once() {
        let _authz_guard = crate::authz::TEST_LOCK.lock().await;
        for (raw, buffers_full) in [(false, true), (false, false), (true, true), (true, false)] {
            let case = format!("raw={raw} buffers_full={buffers_full}");
            crate::authz::test_reset();
            // A second reply is ready, so that a repeated run would be recorded.
            let (target, recorded, server) =
                mock_upstream(vec![(200, "application/json", b"{}".to_vec()); 2]).await;
            let (reply, replies) = capture();
            let provider =
                TunnelProvider::new(reply, Arc::new(move |_, _| Ok(Some(target.clone()))));
            let (tx, mut rx) = mpsc::unbounded_channel();
            let (log, sent) = capture();
            let consumer = TunnelConsumer::new(Arc::new(move |to, message: ProtocolMessage| {
                log(to, message.clone());
                tx.send(message).unwrap();
            }));
            // As in a room, every message is handled in its own task.
            let network = {
                let (provider, consumer, replies) =
                    (provider.clone(), consumer.clone(), replies.clone());
                tokio::spawn(async move {
                    while let Some(message) = rx.recv().await {
                        let (provider, consumer, replies) =
                            (provider.clone(), consumer.clone(), replies.clone());
                        tokio::spawn(async move {
                            provider.handle_message(METERED, message).await;
                            let new: Vec<_> = replies.lock().unwrap().clone();
                            for (_, message) in new {
                                consumer.handle_message("provider", &message);
                            }
                        });
                    }
                })
            };
            let mut jobs = Vec::new();
            if buffers_full {
                hold_buffers(&provider, METERED);
            } else {
                for _ in 0..MAX_REQUESTS_PER_PEER {
                    jobs.push(
                        provider
                            .jobs
                            .try_acquire(METERED, MAX_REQUESTS_PER_PEER)
                            .unwrap(),
                    );
                }
            }
            let body = image_body();
            let task = {
                let (consumer, body) = (consumer.clone(), body.clone());
                tokio::spawn(async move {
                    if raw {
                        let reply = consumer
                            .request_chat("provider", &body, false, TIMEOUT)
                            .await?;
                        let status = reply.status;
                        reply.buffered().await?;
                        Ok(status)
                    } else {
                        consumer
                            .request("provider", "/images/generations", &body, TIMEOUT)
                            .await
                            .map(|reply| reply.status)
                    }
                })
            };
            tokio::time::timeout(Duration::from_secs(10), async {
                while refusals(&replies) == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("refused while busy");
            assert!(recorded.lock().unwrap().is_empty(), "{case}");
            assert_eq!(charged_requests(), 0, "{case}");
            provider
                .pending
                .lock()
                .unwrap()
                .retain(|(_, id), _| !id.starts_with("hold"));
            drop(jobs);

            let status = tokio::time::timeout(Duration::from_secs(10), task)
                .await
                .expect("recovers once there is room")
                .unwrap();
            let status: Result<u16> = status;
            assert_eq!(status.unwrap(), 200, "{case}");
            // Leave time for anything that would run a second time.
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(recorded.lock().unwrap().len(), 1, "{case}");
            assert_eq!(charged_requests(), 1, "{case}");
            assert!(provider.pending.lock().unwrap().is_empty(), "{case}");
            assert_eq!(consumer.pending_count(), 0, "{case}");
            if buffers_full {
                let sent = sent.lock().unwrap();
                let id = |n: usize| match &sent[n].1 {
                    ProtocolMessage::OaiRequest { id, .. } => id.clone(),
                    _ => unreachable!(),
                };
                let first = (0..sent.len()).filter(|n| id(*n) == id(0)).count();
                assert!(first < chunks(&body).len(), "{case}: sent {first} chunks");
            }
            network.abort();
            server.abort();
        }
        crate::authz::test_reset();
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_refusal_before_the_start_is_sent_again() {
        let error = |id: &str, message: &str, code: Option<&str>| ProtocolMessage::OaiError {
            id: id.into(),
            message: message.into(),
            code: code.map(String::from),
        };
        for raw in [false, true] {
            for (part, message, code) in [
                (Some(1), TOO_MANY_REQUESTS, Some("request_rejected")),
                (Some(0), TOO_MANY_PENDING, Some("request_rejected")),
                (None, TOO_MANY_REQUESTS, None),
                (None, TOO_MANY_REQUESTS, Some("upstream_error")),
                (None, "request_rejected", Some("request_rejected")),
                (None, "OAI upstream request failed.", None),
                (None, "OAI upstream request timed out.", None),
            ] {
                let (send, sent) = capture();
                let consumer = TunnelConsumer::new(send);
                let task = {
                    let consumer = consumer.clone();
                    tokio::spawn(async move {
                        if raw {
                            let reply = consumer.request_chat("p", b"{}", true, TIMEOUT).await?;
                            reply.buffered().await.map(|_| ())
                        } else {
                            consumer
                                .request("p", "/systemone", b"{}", TIMEOUT)
                                .await
                                .map(|_| ())
                        }
                    })
                };
                let id = sent_ids(&sent).await[0].clone();
                if let Some(seq) = part {
                    consumer.handle_message(
                        "p",
                        &ProtocolMessage::OaiResponse {
                            id: id.clone(),
                            seq,
                            last: false,
                            data: "eA==".into(),
                            status: None,
                            content_type: None,
                        },
                    );
                }
                consumer.handle_message("p", &error(&id, message, code));
                let err = task.await.unwrap().unwrap_err();
                assert!(!err.is::<ProviderBusy>(), "{raw} {part:?} {message}");
                assert_eq!(sent_ids(&sent).await.len(), 1, "{raw} {part:?} {message}");
                assert_eq!(consumer.pending_count(), 0);
            }
        }
    }

    #[tokio::test]
    async fn chat_receiver_accepts_buffered_v1_reply_and_checks_sender() {
        let (send, sent) = capture();
        let consumer = TunnelConsumer::new(send);
        let task = {
            let consumer = consumer.clone();
            tokio::spawn(async move {
                consumer
                    .request_chat("provider", br#"{"stream":true}"#, true, TIMEOUT)
                    .await
                    .unwrap()
                    .buffered()
                    .await
                    .unwrap()
            })
        };
        let id = loop {
            if let Some((_, ProtocolMessage::OaiRequest { id, .. })) = sent.lock().unwrap().first()
            {
                break id.clone();
            }
            tokio::task::yield_now().await;
        };
        let body = br#"{ "choices":[], "usage":{"completion_tokens":3} }"#;
        let mut msg = ProtocolMessage::OaiResponse {
            id,
            seq: 0,
            last: true,
            data: chunks(body).remove(0),
            status: Some(200),
            content_type: Some("application/json".into()),
        };
        if let ProtocolMessage::OaiResponse { data, .. } = &mut msg {
            *data = chunks(b"untrusted").remove(0);
        }
        consumer.handle_message("other", &msg);
        if let ProtocolMessage::OaiResponse { data, .. } = &mut msg {
            *data = chunks(body).remove(0);
        }
        consumer.handle_message("provider", &msg);
        let reply = task.await.unwrap();
        assert_eq!(reply.body, body);
        assert!(consumer.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn chat_receiver_enforces_total_decoded_stream_cap() {
        let (send, sent) = capture();
        let consumer = TunnelConsumer::new(send);
        let task = {
            let consumer = consumer.clone();
            tokio::spawn(async move {
                let mut reply = consumer
                    .request_chat("provider", br#"{"stream":true}"#, true, TIMEOUT)
                    .await
                    .unwrap();
                let mut total = 0;
                while let Some(chunk) = reply.body.next().await {
                    match chunk {
                        Ok(bytes) => total += bytes.len(),
                        Err(err) => {
                            assert_eq!(err.to_string(), "request_too_large");
                            return total;
                        }
                    }
                }
                panic!("oversized stream was accepted");
            })
        };
        let id = loop {
            if let Some((_, ProtocolMessage::OaiRequest { id, .. })) = sent.lock().unwrap().first()
            {
                break id.clone();
            }
            tokio::task::yield_now().await;
        };
        let data = chunks(&vec![b'x'; CHUNK_SIZE / 4 * 3]).remove(0);
        for seq in 0..=MAX_SEQ {
            consumer.handle_message(
                "provider",
                &ProtocolMessage::OaiResponse {
                    id: id.clone(),
                    seq,
                    last: seq == MAX_SEQ,
                    data: data.clone(),
                    status: (seq == 0).then_some(200),
                    content_type: (seq == 0).then(|| "text/event-stream".into()),
                },
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(task.await.unwrap(), MAX_BYTES);
        assert!(consumer.pending.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn chat_receiver_releases_pending_after_idle_timeout() {
        let (send, sent) = capture();
        let consumer = TunnelConsumer::new(send);
        let task = {
            let consumer = consumer.clone();
            tokio::spawn(async move {
                consumer
                    .request_chat("provider", br#"{"stream":true}"#, true, TIMEOUT)
                    .await
                    .unwrap()
            })
        };
        let id = loop {
            if let Some((_, ProtocolMessage::OaiRequest { id, .. })) = sent.lock().unwrap().first()
            {
                break id.clone();
            }
            tokio::task::yield_now().await;
        };
        consumer.handle_message(
            "provider",
            &ProtocolMessage::OaiResponse {
                id,
                seq: 0,
                last: false,
                data: chunks(b"data: hello\n\n").remove(0),
                status: Some(200),
                content_type: Some("text/event-stream".into()),
            },
        );
        let mut reply = task.await.unwrap();
        assert_eq!(
            &reply.body.next().await.unwrap().unwrap()[..],
            b"data: hello\n\n"
        );
        let err = reply.body.next().await.unwrap().unwrap_err();
        assert!(err.to_string().contains("stalled"));
        assert_eq!(consumer.pending_count(), 0);
    }

    #[tokio::test]
    async fn chat_provider_cancels_active_stream_when_peer_leaves() {
        let _authz_guard = crate::authz::TEST_LOCK.lock().await;
        crate::authz::test_reset();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 4096];
            assert!(socket.read(&mut bytes).await.unwrap() > 0);
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: hello\n\n").await.unwrap();
            // Keep the stream open until the provider drops its upstream body.
            std::future::pending::<()>().await;
        });
        let (send, sent) = capture();
        let provider = TunnelProvider::new(
            send,
            Arc::new(move |_, _| {
                Ok(Some(ResolvedModel {
                    base_url: format!("http://{addr}/v1"),
                    api_key: String::new(),
                    model: "chat-model".into(),
                    reasoning_effort: None,
                    voice: None,
                    lang_voices: HashMap::new(),
                }))
            }),
        );
        let task = {
            let provider = provider.clone();
            tokio::spawn(async move {
                let mut msg = request(
                    "chat-request",
                    0,
                    true,
                    chunks(br#"{"model":"chat-model","stream":true}"#).remove(0),
                    Some("/chat/completions"),
                );
                if let ProtocolMessage::OaiRequest { content_type, .. } = &mut msg {
                    *content_type = Some(CHAT_STREAM_CONTENT_TYPE.into());
                }
                provider.handle_message("consumer", msg).await;
            })
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if sent
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(_, msg)| matches!(msg, ProtocolMessage::OaiResponse { seq: 0, .. }))
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(provider.active_chats.lock().unwrap().len(), 1);
        provider.drop_peer("consumer");
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert!(provider.active_chats.lock().unwrap().is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn consumer_ignores_other_senders_and_reassembles_response() {
        let _authz_guard = crate::authz::TEST_LOCK.lock().await;
        let (send, sent) = capture();
        let consumer = TunnelConsumer::new(send);
        let c = consumer.clone();
        let task = tokio::spawn(async move {
            c.request(
                "provider",
                "/chat/completions",
                b"{}",
                Duration::from_secs(1),
            )
            .await
        });
        let id = loop {
            if let Some((_, ProtocolMessage::OaiRequest { id, .. })) = sent.lock().unwrap().first()
            {
                break id.clone();
            }
            tokio::task::yield_now().await;
        };
        consumer.handle_message(
            "attacker",
            &ProtocolMessage::OaiError {
                id: id.clone(),
                message: "bad".into(),
                code: None,
            },
        );
        consumer.handle_message(
            "provider",
            &ProtocolMessage::OaiResponse {
                id,
                seq: 0,
                last: true,
                data: "eA==".into(),
                status: Some(201),
                content_type: Some("text/plain".into()),
            },
        );
        let result = task.await.unwrap().unwrap();
        assert_eq!(result.body, b"x");
        assert_eq!(result.status, 201);
        assert_eq!(result.content_type, "text/plain");
        assert!(consumer.pending.lock().unwrap().is_empty());
    }

    #[test]
    fn rewrite_object_keeps_nested_key_order_and_rewrites_top_level() {
        let input = br#"{"temperature":1,"model":"asked","questions":{"q":{"type":"choice","criteria":{"zebra":"z","apple":null}}},"state":"s"}"#;
        let out = rewrite_object(
            input,
            &[("model", json!("served")), ("stream", json!(false))],
            &["temperature"],
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(
            text,
            r#"{"model":"served","questions":{"q":{"type":"choice","criteria":{"zebra":"z","apple":null}}},"state":"s","stream":false}"#
        );
        let dup = rewrite_object(
            br#"{"model":"a","model":"b"}"#,
            &[("model", json!("c"))],
            &[],
        )
        .unwrap();
        assert_eq!(dup, br#"{"model":"c"}"#);
        assert!(rewrite_object(b"[1]", &[], &[]).is_err());
        assert!(rewrite_object(b"", &[], &[]).is_err());
    }

    #[test]
    fn rewrite_object_keeps_matching_raw_body_and_collapses_duplicate_routing_fields() {
        let set = [("model", json!("game-model")), ("stream", json!(false))];
        let body = br#"{ "model": "game-model", "stream": false, "image": "AA==" }"#;
        assert_eq!(rewrite_object(body, &set, &[]).unwrap(), body);
        let duplicate = br#"{"model":"other-model","model":"game-model","stream":true,"stream":false,"image":"AA=="}"#;
        let rewritten = br#"{"model":"game-model","stream":false,"image":"AA=="}"#;
        assert_eq!(rewrite_object(duplicate, &set, &[]).unwrap(), rewritten);
    }

    #[tokio::test]
    async fn models_get_and_embeddings_post_are_forwarded_to_the_selected_upstream() {
        let _authz_guard = crate::authz::TEST_LOCK.lock().await;
        for (path, method, request_body, response_body) in [
            (
                "/models",
                "GET",
                json!(null),
                json!({"data":[{"id":"raw"}]}),
            ),
            (
                "/embeddings",
                "POST",
                json!({"model":"raw","input":"hello"}),
                json!({"data":[{"embedding":[0.5]}]}),
            ),
            (
                "/systemone",
                "POST",
                json!({"model":"raw","state":"hi","questions":{"q":{"type":"noul","instructions":"?"}}}),
                json!({"model":"raw","answers":{"q":{"type":"noul","noul":0.9}}}),
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let expected_line = format!("{method} /v1{path} HTTP/1.1");
            let response_bytes = serde_json::to_vec(&response_body).unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                loop {
                    let mut buf = [0; 4096];
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&buf[..n]);
                    if let Some(end) = bytes.windows(4).position(|s| s == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&bytes[..end]);
                        let length: usize = headers
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|s| s.trim().parse().unwrap())
                            })
                            .unwrap_or(0);
                        if bytes.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                assert!(String::from_utf8_lossy(&bytes).starts_with(&expected_line));
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", response_bytes.len()).as_bytes()).await.unwrap();
                socket.write_all(&response_bytes).await.unwrap();
            });
            let (send, sent) = capture();
            let provider = TunnelProvider::new(
                send,
                Arc::new(move |_, _| {
                    Ok(Some(ResolvedModel {
                        base_url: format!("http://{addr}/v1"),
                        api_key: String::new(),
                        model: "raw".into(),
                        reasoning_effort: None,
                        voice: None,
                        lang_voices: HashMap::new(),
                    }))
                }),
            );
            let mut msg = request(
                "r",
                0,
                true,
                if method == "GET" {
                    String::new()
                } else {
                    chunks(&serde_json::to_vec(&request_body).unwrap()).remove(0)
                },
                Some(path),
            );
            if let ProtocolMessage::OaiRequest { method: m, .. } = &mut msg {
                *m = Some(method.into());
            }
            provider.handle_message("consumer", msg).await;
            server.await.unwrap();
            let sent = sent.lock().unwrap();
            let ProtocolMessage::OaiResponse { data, status, .. } = &sent[0].1 else {
                panic!("response");
            };
            assert_eq!(*status, Some(200));
            assert_eq!(
                serde_json::from_slice::<Value>(
                    &base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .unwrap()
                )
                .unwrap(),
                response_body
            );
        }
    }
}
