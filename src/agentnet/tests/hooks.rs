use std::collections::VecDeque;
use std::future::pending;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::*;
use crate::agentnet::GLOBAL;
use crate::agentnet::tests::records::Scratch;

const LOCAL: &str = "http://localhost:3000/events";
const PRIVATE: &str = "0123456789abcdef0123456789abcdef";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::agentnet) struct Attempt {
    pub url: Url,
    pub signature: String,
    pub body: bytes::Bytes,
    at: Instant,
}

#[derive(Clone, Copy)]
enum Reply {
    Fail,
    Hang,
}

struct FakeSender {
    attempts: mpsc::UnboundedSender<Attempt>,
    replies: Mutex<VecDeque<Reply>>,
}

#[async_trait]
impl Sender for FakeSender {
    async fn post(&self, url: &Url, signature: &str, body: bytes::Bytes) -> Result<(), SendError> {
        self.attempts
            .send(Attempt {
                url: url.clone(),
                signature: signature.into(),
                body,
                at: Instant::now(),
            })
            .unwrap();
        let reply = self.replies.lock().unwrap().pop_front();
        match reply {
            Some(Reply::Fail) => Err(SendError::Http(reqwest::StatusCode::SERVICE_UNAVAILABLE)),
            Some(Reply::Hang) => pending().await,
            None => Ok(()),
        }
    }
}

fn fake(
    dir: &Path,
    replies: impl IntoIterator<Item = Reply>,
) -> (Arc<Hooks>, mpsc::UnboundedReceiver<Attempt>) {
    let (attempts, receiver) = mpsc::unbounded_channel();
    let sender = Arc::new(FakeSender {
        attempts,
        replies: Mutex::new(replies.into_iter().collect()),
    });
    (
        Arc::new(Hooks::load(dir, sender, |_| Some(false)).unwrap()),
        receiver,
    )
}

pub(in crate::agentnet) fn successful_hooks(
    dir: &Path,
) -> (Arc<Hooks>, mpsc::UnboundedReceiver<Attempt>) {
    fake(dir, [])
}

fn enqueue(hooks: &Arc<Hooks>, net: &str, topic: &str) {
    hooks.enqueue(
        net,
        "did:key:publisher",
        123,
        &Publication {
            topic: topic.into(),
            data: json!({"answer": 42}),
        },
        &CancellationToken::new(),
    );
}

#[test]
fn loopback_is_the_default_and_other_http_destinations_require_opt_in() {
    for url in [
        LOCAL,
        "http://127.0.0.1:3000/",
        "https://[::1]/",
        "http://LOCALHOST/",
    ] {
        destination(url, false).unwrap();
    }
    for url in [
        "http://0.0.0.0/",
        "http://10.0.0.1/",
        "http://[::]/",
        "http://localhost.example.test/",
        "https://example.test/events",
    ] {
        assert!(destination(url, false).is_err(), "{url}");
        destination(url, true).unwrap();
    }
    for url in [
        "file:///tmp/events",
        "http:///%",
        "http://user:pass@localhost/",
        "http://localhost/#fragment",
        "http://localhost:0/",
        "http://local\nhost/",
    ] {
        assert!(destination(url, true).is_err(), "{url:?}");
    }
}

#[test]
fn signs_raw_payload_bytes_with_hmac_sha256() {
    // RFC 4231, test case 1.
    assert_eq!(
        signature(&[0x0b; 20], b"Hi There"),
        "sha256=b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
}

#[tokio::test(start_paused = true)]
async fn matching_is_scoped_to_network_and_uses_subscription_wildcards() {
    let dir = Scratch::new();
    let (hooks, mut attempts) = successful_hooks(&dir.0);
    let (recursive, _) = hooks.add(GLOBAL, "news/**", LOCAL, false).unwrap();
    hooks
        .add(GLOBAL, "news/*", "http://localhost/flat", false)
        .unwrap();
    hooks
        .add(PRIVATE, "news/**", "http://localhost/private", false)
        .unwrap();
    assert!(hooks.add(GLOBAL, "news/*/bad", LOCAL, false).is_err());
    assert_eq!(hooks.patterns(GLOBAL), ["news/*", "news/**"]);

    enqueue(&hooks, GLOBAL, "news/ja/local");
    enqueue(&hooks, GLOBAL, "news//ja");
    enqueue(&hooks, GLOBAL, "news");
    let attempt = attempts.recv().await.unwrap();
    assert_eq!(attempt.url.as_str(), recursive.url);
    let payload: Value = serde_json::from_slice(&attempt.body).unwrap();
    assert!(valid_id(payload["delivery_id"].as_str().unwrap()));
    assert_eq!(payload["topic"], "news/ja/local");
    assert_eq!(payload["data"], json!({"answer": 42}));
    assert_eq!(payload["net"], GLOBAL);
    assert_eq!(payload["from"], "did:key:publisher");
    assert_eq!(payload["received_at_ms"], 123);
    assert!(attempts.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn persistence_keeps_the_same_secret_and_retries_keep_the_same_body() {
    let dir = Scratch::new();
    let (hooks, _) = successful_hooks(&dir.0);
    let (hook, secret) = hooks.add(GLOBAL, "news/ja", LOCAL, false).unwrap();
    drop(hooks);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.0.join(FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let (hooks, mut attempts) = fake(&dir.0, [Reply::Fail, Reply::Hang]);
    let listed = serde_json::to_value(hooks.list(None)).unwrap();
    assert_eq!(listed[0]["id"], hook.id);
    assert!(listed[0].get("secret").is_none());
    assert!(hooks.list(Some(PRIVATE)).is_empty());

    enqueue(&hooks, GLOBAL, "news/ja");
    let first = attempts.recv().await.unwrap();
    let second = attempts.recv().await.unwrap();
    let third = attempts.recv().await.unwrap();
    let key = hex::decode(secret).unwrap();
    assert_eq!(first.signature, signature(&key, &first.body));
    assert_eq!(first.body, second.body);
    assert_eq!(first.body, third.body);
    assert_eq!(first.signature, second.signature);
    assert_eq!(first.signature, third.signature);
    assert_eq!(second.at - first.at, Duration::from_secs(1));
    assert_eq!(
        third.at - second.at,
        ATTEMPT_TIMEOUT + Duration::from_secs(2)
    );

    hooks.remove(&hook.id).unwrap();
    drop(hooks);
    let (hooks, _) = successful_hooks(&dir.0);
    assert!(hooks.list(None).is_empty());
    assert!(hooks.remove(&hook.id).is_err());
}

#[tokio::test(start_paused = true)]
async fn failed_deliveries_stop_after_the_attempt_limit() {
    let dir = Scratch::new();
    let (hooks, mut attempts) = fake(&dir.0, [Reply::Fail; MAX_ATTEMPTS as usize]);
    hooks.add(GLOBAL, "news/ja", LOCAL, false).unwrap();
    enqueue(&hooks, GLOBAL, "news/ja");
    let first = attempts.recv().await.unwrap();
    for elapsed in [1, 3, 7] {
        let next = attempts.recv().await.unwrap();
        assert_eq!(next.at - first.at, Duration::from_secs(elapsed));
        assert_eq!(next.body, first.body);
    }
    tokio::time::advance(Duration::from_secs(30)).await;
    assert!(attempts.try_recv().is_err());
    assert_eq!(hooks.pending.available_permits(), MAX_PENDING);
}

#[tokio::test(start_paused = true)]
async fn pending_and_in_flight_deliveries_are_bounded_and_removal_cancels_them() {
    let dir = Scratch::new();
    let (hooks, mut attempts) = fake(&dir.0, [Reply::Hang; MAX_IN_FLIGHT]);
    let (hook, _) = hooks.add(GLOBAL, "news/ja", LOCAL, false).unwrap();
    for _ in 0..=MAX_PENDING {
        enqueue(&hooks, GLOBAL, "news/ja");
    }
    assert_eq!(hooks.pending.available_permits(), 0);
    for _ in 0..MAX_IN_FLIGHT {
        attempts.recv().await.unwrap();
    }
    assert_eq!(hooks.in_flight.available_permits(), 0);
    assert!(attempts.try_recv().is_err());

    hooks.remove(&hook.id).unwrap();
    let pending = tokio::time::timeout(
        Duration::from_secs(30),
        hooks.pending.acquire_many(MAX_PENDING as u32),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(attempts.try_recv().is_err());
    drop(pending);
    assert_eq!(hooks.in_flight.available_permits(), MAX_IN_FLIGHT);
}

#[tokio::test(start_paused = true)]
async fn a_saved_external_hook_stays_paused_when_external_urls_are_disabled() {
    let dir = Scratch::new();
    let (hooks, _) = successful_hooks(&dir.0);
    let url = "https://example.test/events";
    assert!(hooks.add(GLOBAL, "news/ja", url, false).is_err());
    hooks.add(GLOBAL, "news/ja", url, true).unwrap();
    drop(hooks);

    let (hooks, mut attempts) = successful_hooks(&dir.0);
    assert_eq!(hooks.list(None).len(), 1);
    assert!(hooks.patterns(GLOBAL).is_empty());
    enqueue(&hooks, GLOBAL, "news/ja");
    let _pending = hooks
        .pending
        .acquire_many(MAX_PENDING as u32)
        .await
        .unwrap();
    assert!(attempts.try_recv().is_err());
}

#[test]
fn hook_registration_capacity_is_persistent() {
    let dir = Scratch::new();
    let (hooks, _) = successful_hooks(&dir.0);
    for _ in 0..MAX_HOOKS {
        hooks.add(GLOBAL, "news/ja", LOCAL, false).unwrap();
    }
    drop(hooks);
    let (reloaded, _) = successful_hooks(&dir.0);
    assert_eq!(reloaded.list(None).len(), MAX_HOOKS);
    assert!(reloaded.add(GLOBAL, "news/ja", LOCAL, false).is_err());
}
