//! Persistent webhook registrations and bounded, asynchronous delivery.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use hmac::{Hmac, Mac};
use rand::{RngCore, rngs::OsRng};
use reqwest::header::{CONTENT_TYPE, HeaderValue};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

use super::pubsub::{Publication, matches_topic, valid_subscription};
use super::wire::{fresh_id, valid_id};

#[cfg(test)]
#[path = "tests/hooks.rs"]
pub(super) mod tests;

const FILE: &str = "agentnet-hooks.json";
pub(super) const MAX_HOOKS: usize = 32;
const MAX_URL_BYTES: usize = 2048;
const MAX_PENDING: usize = 128;
const MAX_IN_FLIGHT: usize = 8;
const MAX_ATTEMPTS: u32 = 4;
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);
const SIGNATURE_HEADER: &str = "X-Mistl-Signature";

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct HookInfo {
    pub id: String,
    pub net: String,
    pub pattern: String,
    pub url: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct Hook {
    #[serde(flatten)]
    info: HookInfo,
    secret: [u8; 32],
    #[serde(skip)]
    removed: CancellationToken,
}

pub(super) struct Hooks {
    path: PathBuf,
    registrations: Mutex<Vec<Hook>>,
    sender: Arc<dyn Sender>,
    // None when AgentNet or external connections are off.
    policy: Box<dyn Fn(&str) -> Option<bool> + Send + Sync>,
    pending: Arc<Semaphore>,
    in_flight: Semaphore,
}

impl Hooks {
    pub fn open(
        dir: &Path,
        policy: impl Fn(&str) -> Option<bool> + Send + Sync + 'static,
    ) -> Result<Self> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .resolve_to_addrs(
                "localhost",
                &[
                    SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 0)),
                    SocketAddr::from(([127, 0, 0, 1], 0)),
                ],
            )
            .build()
            .context("creating AgentNet HTTP client")?;
        Self::load(dir, Arc::new(HttpSender(client)), policy)
    }

    fn load(
        dir: &Path,
        sender: Arc<dyn Sender>,
        policy: impl Fn(&str) -> Option<bool> + Send + Sync + 'static,
    ) -> Result<Self> {
        let path = dir.join(FILE);
        crate::statefile::restrict_existing(&path);
        let registrations: Vec<Hook> = crate::statefile::read(dir, FILE)?;
        ensure!(
            registrations.len() <= MAX_HOOKS,
            "too many saved AgentNet hooks"
        );
        let mut ids = BTreeSet::new();
        for hook in &registrations {
            ensure!(
                valid_id(&hook.info.id)
                    && ids.insert(&hook.info.id)
                    && super::valid_net(&hook.info.net)
                    && valid_subscription(&hook.info.pattern),
                "invalid saved AgentNet hook"
            );
            destination(&hook.info.url, true)?;
        }
        Ok(Self {
            path,
            registrations: Mutex::new(registrations),
            sender,
            policy: Box::new(policy),
            pending: Arc::new(Semaphore::new(MAX_PENDING)),
            in_flight: Semaphore::new(MAX_IN_FLIGHT),
        })
    }

    pub fn add(
        &self,
        net: &str,
        pattern: &str,
        url: &str,
        allow_external: bool,
    ) -> Result<(HookInfo, String)> {
        ensure!(valid_subscription(pattern), "invalid agentnet subscription");
        let url = destination(url, allow_external)?;
        let mut registrations = self.registrations.lock().expect("AgentNet hooks");
        ensure!(
            registrations.len() < MAX_HOOKS,
            "AgentNet hook limit is {MAX_HOOKS}"
        );
        let mut secret = [0; 32];
        OsRng
            .try_fill_bytes(&mut secret)
            .context("generating AgentNet hook secret")?;
        let info = HookInfo {
            id: fresh_id(),
            net: net.into(),
            pattern: pattern.into(),
            url: url.into(),
        };
        let mut next = registrations.clone();
        next.push(Hook {
            info: info.clone(),
            secret,
            removed: CancellationToken::new(),
        });
        self.save(&next)?;
        *registrations = next;
        Ok((info, hex::encode(secret)))
    }

    pub fn list(&self, net: Option<&str>) -> Vec<HookInfo> {
        self.registrations
            .lock()
            .expect("AgentNet hooks")
            .iter()
            .filter(|hook| net.is_none_or(|net| net == hook.info.net))
            .map(|hook| hook.info.clone())
            .collect()
    }

    pub fn remove(&self, id: &str) -> Result<HookInfo> {
        let mut registrations = self.registrations.lock().expect("AgentNet hooks");
        let index = registrations
            .iter()
            .position(|hook| hook.info.id == id)
            .context("unknown AgentNet hook ID")?;
        let mut next = registrations.clone();
        let hook = next.remove(index);
        self.save(&next)?;
        hook.removed.cancel();
        *registrations = next;
        Ok(hook.info)
    }

    fn save(&self, registrations: &[Hook]) -> Result<()> {
        crate::statefile::write_private(&self.path, &serde_json::to_vec_pretty(registrations)?)
    }

    pub fn patterns(&self, net: &str) -> Vec<String> {
        let Some(allow_external) = (self.policy)(net) else {
            return Vec::new();
        };
        self.registrations
            .lock()
            .expect("AgentNet hooks")
            .iter()
            .filter(|hook| {
                hook.info.net == net && destination(&hook.info.url, allow_external).is_ok()
            })
            .map(|hook| hook.info.pattern.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn enqueue(
        self: &Arc<Self>,
        net: &str,
        from: &str,
        received_at_ms: u64,
        publication: &Publication,
        stopped: &CancellationToken,
    ) {
        let registrations = self.registrations.lock().expect("AgentNet hooks");
        let mut event = None;
        let mut dropped = 0;
        for hook in registrations.iter().filter(|hook| {
            hook.info.net == net && matches_topic(&hook.info.pattern, &publication.topic)
        }) {
            let Ok(permit) = self.pending.clone().try_acquire_owned() else {
                dropped += 1;
                continue;
            };
            let event = event
                .get_or_insert_with(|| {
                    Arc::new(Event {
                        publication: publication.clone(),
                        net: net.into(),
                        from: from.into(),
                        received_at_ms,
                    })
                })
                .clone();
            let hook = hook.clone();
            let hooks = self.clone();
            let stopped = stopped.clone();
            tokio::spawn(async move {
                let _permit = permit;
                tokio::select! {
                    biased;
                    _ = hook.removed.cancelled() => {}
                    _ = stopped.cancelled() => {}
                    _ = hooks.deliver(&hook, &event) => {}
                }
            });
        }
        if dropped > 0 {
            tracing::warn!(%net, dropped, "AgentNet webhooks dropped: delivery queue full");
        }
    }

    async fn deliver(&self, hook: &Hook, event: &Event) {
        let id = fresh_id();
        let body = match serde_json::to_vec(&Payload {
            event,
            delivery_id: &id,
        }) {
            Ok(body) => bytes::Bytes::from(body),
            Err(_) => {
                tracing::warn!(hook_id = %hook.info.id, delivery_id = %id, "AgentNet webhook dropped: invalid JSON body");
                return;
            }
        };
        let signature = signature(&hook.secret, &body);
        for attempt in 1..=MAX_ATTEMPTS {
            let result = {
                let _slot = self
                    .in_flight
                    .acquire()
                    .await
                    .expect("AgentNet webhook slots");
                let url = (self.policy)(&event.net)
                    .and_then(|allow_external| destination(&hook.info.url, allow_external).ok());
                let Some(url) = url else {
                    tracing::warn!(hook_id = %hook.info.id, delivery_id = %id, "AgentNet webhook dropped: delivery disabled by configuration");
                    return;
                };
                tokio::time::timeout(
                    ATTEMPT_TIMEOUT,
                    self.sender.post(&url, &signature, body.clone()),
                )
                .await
                .unwrap_or(Err(SendError::Timeout))
            };
            match result {
                Ok(()) => return,
                Err(error) if attempt == MAX_ATTEMPTS => {
                    tracing::warn!(hook_id = %hook.info.id, delivery_id = %id, %error, "AgentNet webhook dropped: attempts exhausted");
                }
                Err(_) => tokio::time::sleep(Duration::from_secs(1 << (attempt - 1))).await,
            }
        }
    }
}

#[derive(Serialize)]
struct Event {
    #[serde(flatten)]
    publication: Publication,
    net: String,
    from: String,
    received_at_ms: u64,
}

#[derive(Serialize)]
struct Payload<'a> {
    #[serde(flatten)]
    event: &'a Event,
    delivery_id: &'a str,
}

fn destination(raw: &str, allow_external: bool) -> Result<Url> {
    ensure!(
        raw.len() <= MAX_URL_BYTES && !raw.chars().any(char::is_control),
        "invalid AgentNet webhook URL"
    );
    let url = Url::parse(raw).map_err(|_| anyhow::anyhow!("invalid AgentNet webhook URL"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.port() != Some(0)
            && url.as_str().len() <= MAX_URL_BYTES,
        "AgentNet webhooks require HTTP(S) URLs without credentials or fragments"
    );
    let loopback = match url.host().context("AgentNet webhook URL needs a host")? {
        Host::Domain(host) => host == "localhost",
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    };
    ensure!(
        loopback || allow_external,
        "AgentNet webhooks require a loopback URL unless agentnet.hook_allow_external is enabled"
    );
    Ok(url)
}

fn signature(key: &[u8], body: &[u8]) -> String {
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

#[derive(thiserror::Error, Debug)]
enum SendError {
    #[error("request failed")]
    Request,
    #[error("HTTP {0}")]
    Http(reqwest::StatusCode),
    #[error("timed out")]
    Timeout,
}

#[async_trait]
trait Sender: Send + Sync {
    async fn post(&self, url: &Url, signature: &str, body: bytes::Bytes) -> Result<(), SendError>;
}

struct HttpSender(reqwest::Client);

#[async_trait]
impl Sender for HttpSender {
    async fn post(&self, url: &Url, signature: &str, body: bytes::Bytes) -> Result<(), SendError> {
        let mut signature = HeaderValue::from_str(signature).expect("hex HMAC is a valid header");
        signature.set_sensitive(true);
        let response = self
            .0
            .post(url.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(SIGNATURE_HEADER, signature)
            .body(body)
            .send()
            .await
            .map_err(|_| SendError::Request)?;
        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            Err(SendError::Http(status))
        }
    }
}
