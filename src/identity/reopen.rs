//! Reopening an expired `tunnel` grant with the user's approval at the root.
//!
//! The `mist-reopen` message is specified in the protocol repository:
//! `docs/plans/auth/grant.md`, section "再開の依頼".

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use mist_auth::state::DeviceKind;
use serde_json::{Value, json};

use super::grants::{self, Scope};
use crate::daemon::AppState;
use crate::net::session::{self, AuthenticatedPeer, Purpose};

const TAG: &str = "mist-reopen";
const MAX_BYTES: usize = 1024;
const PENDING_MS: i64 = 5 * 60_000;
const MAX_PENDING: usize = 32;
const MAX_ASKED: usize = 3;
const ASK_WINDOW_MS: i64 = 3_600_000;

#[derive(Clone)]
struct Pending {
    id: String,
    did: String,
    kind: DeviceKind,
    scope: Scope,
    requested_at: i64,
    peer: Option<AuthenticatedPeer>,
}

#[derive(Default)]
struct Book {
    pending: Vec<Pending>,
    /// Times of each device's new requests, kept across reconnects and denials.
    asked: HashMap<String, Vec<i64>>,
}

impl Book {
    fn prune(&mut self, now: i64) {
        self.pending
            .retain(|p| (p.requested_at..p.requested_at + PENDING_MS).contains(&now));
        self.asked.retain(|_, times| {
            times.retain(|at| (*at..*at + ASK_WINDOW_MS).contains(&now));
            !times.is_empty()
        });
    }

    /// Whether a request of `did` is now waiting, and whether it is a new one.
    fn ask(&mut self, did: &str, kind: DeviceKind, scope: Scope, now: i64) -> (bool, bool) {
        self.prune(now);
        if self.pending.iter().any(|p| p.did == did) {
            return (true, false);
        }
        if self.pending.len() >= MAX_PENDING
            || self.asked.get(did).is_some_and(|t| t.len() >= MAX_ASKED)
        {
            return (false, false);
        }
        self.asked.entry(did.to_owned()).or_default().push(now);
        self.pending.push(Pending {
            id: hex::encode(rand::random::<[u8; 4]>()),
            did: did.to_owned(),
            kind,
            scope,
            requested_at: now,
            peer: None,
        });
        (true, true)
    }

    fn take(&mut self, id: &str, now: i64) -> Option<Pending> {
        self.prune(now);
        let index = self.pending.iter().position(|p| p.id == id)?;
        Some(self.pending.remove(index))
    }

    fn put_back(&mut self, request: Pending) {
        if !self.pending.iter().any(|p| p.did == request.did) {
            self.pending.push(request);
        }
    }
}

static BOOK: LazyLock<Mutex<Book>> = LazyLock::new(Mutex::default);
/// The root this device last asked, and its answer.
static ASKED: Mutex<Option<Asked>> = Mutex::new(None);

struct Asked {
    root: String,
    answer: Option<String>,
}

/// Keeps `state` only if it comes from the root that was asked.
fn take_answer(asked: &mut Option<Asked>, from: &str, state: String) {
    if let Some(asked) = asked.as_mut().filter(|asked| asked.root == from) {
        asked.answer = Some(state);
    }
}

fn book() -> MutexGuard<'static, Book> {
    BOOK.lock().unwrap_or_else(PoisonError::into_inner)
}

fn asked() -> MutexGuard<'static, Option<Asked>> {
    ASKED.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, PartialEq, Eq)]
enum Wire {
    Request,
    Result(String),
}

fn parse(bytes: &[u8]) -> Option<Wire> {
    if bytes.len() > MAX_BYTES {
        return None;
    }
    let doc = mist_auth::canonical::parse(bytes).ok()?;
    let fields = doc.as_object()?.len();
    let field = |name: &str| doc.get(name).and_then(Value::as_str);
    if field("t") != Some(TAG)
        || doc.get("v").and_then(Value::as_i64) != Some(1)
        || field("use") != Some("tunnel")
    {
        return None;
    }
    match (field("type")?, fields) {
        ("request", 4) => Some(Wire::Request),
        ("result", 5) => match field("state")? {
            state @ ("pending" | "denied" | "unavailable") => Some(Wire::Result(state.into())),
            _ => None,
        },
        _ => None,
    }
}

fn send(peer: &AuthenticatedPeer, message: &Value) -> Result<()> {
    session::send_authenticated(peer, Purpose::Capability, &serde_json::to_vec(message)?)
}

fn result(state: &str) -> Value {
    json!({"t": TAG, "v": 1, "type": "result", "use": "tunnel", "state": state})
}

/// Handles a `mist-reopen` message of an authenticated capability session.
/// `own` is this identity; `listed` is the peer's kind if it is our device.
pub(crate) fn on_message(
    peer: &AuthenticatedPeer,
    own: &str,
    listed: Option<DeviceKind>,
    bytes: &[u8],
) {
    let Some(message) = parse(bytes) else {
        return;
    };
    let kind = match message {
        Wire::Result(state) => {
            tracing::debug!(root = peer.did(), %state, "tunnel reopen answer");
            take_answer(&mut asked(), peer.did(), state);
            return;
        }
        Wire::Request => match listed {
            Some(kind) => kind,
            None => return,
        },
    };
    let now = Utc::now().timestamp_millis();
    // A device of another mistl cannot issue, so it must not promise to.
    let scope = super::join::ensure_can_issue()
        .and_then(|()| grants::reopen_scope(own, peer.did(), now))
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot take a tunnel reopen request");
            None
        });
    let waiting = scope.is_some_and(|scope| {
        let mut book = book();
        let (waiting, new) = book.ask(peer.did(), kind, scope, now);
        if let Some(request) = book.pending.iter_mut().find(|p| p.did == peer.did()) {
            request.peer = Some(peer.clone());
        }
        if new {
            tracing::info!(
                device = peer.did(),
                "A device asks to reopen its tunnel grant: mistl key reopen-requests"
            );
        }
        waiting
    });
    let state = if waiting { "pending" } else { "unavailable" };
    if let Err(error) = send(peer, &result(state)) {
        tracing::debug!(%error, "could not answer a tunnel reopen request");
    }
}

fn list() -> Value {
    let mut book = book();
    book.prune(Utc::now().timestamp_millis());
    let requests: Vec<_> = book
        .pending
        .iter()
        .map(|p| {
            json!({
                "id": p.id, "did": p.did, "kind": p.kind,
                "last_valid_at": p.scope.last_valid_at, "use": "tunnel",
                "actions": p.scope.actions, "resource": p.scope.resource,
                "lifetime_ms": p.scope.lifetime_ms, "requested_at": p.requested_at,
                "expires_at": p.requested_at + PENDING_MS,
            })
        })
        .collect();
    json!({ "requests": requests })
}

/// A current capability session with `did`.
async fn session_with(did: &str) -> Option<AuthenticatedPeer> {
    for (room, node, verified) in crate::net::peer_auth::verified_peers() {
        if verified == did
            && let Ok(peer) = crate::auth_state::capability_peer(&room, &node).await
            && peer.did() == did
        {
            return Some(peer);
        }
    }
    None
}

async fn approve(id: &str, app: &AppState) -> Result<Value> {
    const GONE: &str = "this grant can no longer be reopened (revoked, conflicting, or too old)";
    super::join::ensure_can_issue()?;
    let identity = super::current(app).await?;
    let now = Utc::now().timestamp_millis();
    let request = book().take(id, now).context("no such pending request")?;
    if grants::reopen_scope(identity.did(), &request.did, now)?.is_none() {
        bail!(GONE);
    }
    let Some(peer) = session_with(&request.did).await else {
        book().put_back(request);
        bail!("the device is not connected, so nothing was issued; approve again once it is");
    };
    let now = Utc::now().timestamp_millis();
    match grants::reopen(&identity, &request.did, now, |documents| {
        crate::auth_state::send_issued(&peer, documents)
    }) {
        Ok(true) => Ok(json!({ "approved": id, "did": request.did })),
        Ok(false) => bail!(GONE),
        Err(error) => {
            book().put_back(request);
            Err(error)
        }
    }
}

fn deny(id: &str) -> Result<Value> {
    let request = book()
        .take(id, Utc::now().timestamp_millis())
        .context("no such pending request")?;
    if let Some(peer) = &request.peer
        && let Err(error) = send(peer, &result("denied"))
    {
        tracing::debug!(%error, "could not tell the device about the denial");
    }
    Ok(json!({ "denied": id, "did": request.did }))
}

/// Asks the connected root that issued our expired `tunnel` grant.
async fn request(app: &AppState) -> Result<Value> {
    let identity = super::current(app).await?;
    let now = Utc::now().timestamp_millis();
    for root in crate::authz::expired_tunnel_issuers(identity.did(), now)? {
        let Some(peer) = session_with(&root).await else {
            continue;
        };
        // Before sending: the answer may come at once.
        *asked() = Some(Asked {
            root: root.clone(),
            answer: None,
        });
        send(
            &peer,
            &json!({"t": TAG, "v": 1, "type": "request", "use": "tunnel"}),
        )?;
        for _ in 0..50 {
            let state = asked()
                .as_ref()
                .filter(|asked| asked.root == root)
                .and_then(|asked| asked.answer.clone());
            if let Some(state) = state {
                return Ok(json!({ "root": root, "state": state }));
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        return Ok(json!({ "root": root, "state": "no-answer" }));
    }
    bail!("the mistl that issued the expired tunnel grant is not connected")
}

pub(crate) async fn handle(cmd: &str, args: Value, app: &AppState) -> Result<Value> {
    let id = || args["id"].as_str().context("missing `id`");
    match cmd {
        "key.reopen.request" => request(app).await,
        "key.reopen.list" => Ok(list()),
        "key.reopen.approve" => approve(id()?, app).await,
        "key.reopen.deny" => deny(id()?),
        _ => bail!("unknown identity command: {cmd}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(book: &mut Book, did: &str, now: i64) -> (bool, bool) {
        let scope = Scope {
            last_valid_at: 0,
            actions: json!(["connect"]),
            resource: json!("*"),
            lifetime_ms: 1,
        };
        book.ask(did, DeviceKind::Native, scope, now)
    }

    #[test]
    fn a_repeat_neither_adds_nor_extends_and_requests_expire() {
        let mut book = Book::default();
        assert_eq!(ask(&mut book, "a", 0), (true, true));
        assert_eq!(ask(&mut book, "a", PENDING_MS - 1), (true, false));
        assert_eq!(book.pending.len(), 1);
        let id = book.pending[0].id.clone();
        assert!(book.take(&id, PENDING_MS).is_none(), "expired");
    }

    #[test]
    fn requests_are_limited_per_device_and_in_total() {
        let mut book = Book::default();
        for now in 0..3 {
            assert_eq!(ask(&mut book, "a", now), (true, true));
            let id = book.pending[0].id.clone();
            assert!(book.take(&id, now).is_some(), "denied");
        }
        assert_eq!(ask(&mut book, "a", 3), (false, false));
        assert_eq!(ask(&mut book, "a", ASK_WINDOW_MS + 3), (true, true));
        for i in 1..MAX_PENDING {
            assert!(ask(&mut book, &i.to_string(), ASK_WINDOW_MS + 4).0);
        }
        assert_eq!(ask(&mut book, "full", ASK_WINDOW_MS + 5), (false, false));
    }

    #[test]
    fn only_the_asked_root_can_answer() {
        let mut asked = None;
        take_answer(&mut asked, "root", "pending".into());
        assert!(asked.is_none(), "nothing was asked");
        asked = Some(Asked {
            root: "root".into(),
            answer: None,
        });
        take_answer(&mut asked, "other", "denied".into());
        assert_eq!(asked.as_ref().unwrap().answer, None);
        take_answer(&mut asked, "root", "pending".into());
        take_answer(&mut asked, "other", "denied".into());
        assert_eq!(asked.unwrap().answer.as_deref(), Some("pending"));
    }

    /// `auth-message-v1.json` is a copy from the protocol repository
    /// (`docs/data-contracts/test-vectors/`).
    #[test]
    fn shared_vectors() {
        let file: Value =
            serde_json::from_str(include_str!("../auth_state/fixtures/auth-message-v1.json"))
                .unwrap();
        let mut count = 0;
        for case in file["cases"].as_array().unwrap() {
            if case["kind"] != "reopen" {
                continue;
            }
            count += 1;
            let (input, expected) = (&case["input"], &case["expected"]);
            let mut message = input["message"].as_str().unwrap().as_bytes().to_vec();
            if let Some(size) = input["padTo"].as_u64() {
                message.resize(size as usize, b' ');
            }
            let want = (expected["accepted"] == true).then(|| match expected["state"].as_str() {
                Some(state) => Wire::Result(state.into()),
                None => Wire::Request,
            });
            assert_eq!(parse(&message), want, "{}", case["id"]);
        }
        assert_eq!(count, 17);
    }

    #[test]
    fn only_exact_messages_are_read() {
        let ok = br#"{"t":"mist-reopen","v":1,"type":"request","use":"tunnel"}"#;
        assert_eq!(parse(ok), Some(Wire::Request));
        assert_eq!(
            parse(result("denied").to_string().as_bytes()),
            Some(Wire::Result("denied".into()))
        );
        for bad in [
            r#"{"t":"mist-reopen","v":1,"type":"request","use":"chat"}"#,
            r#"{"t":"mist-reopen","v":1,"type":"request","use":"tunnel","did":"x"}"#,
            r#"{"t":"mist-reopen","v":2,"type":"request","use":"tunnel"}"#,
            r#"{"t":"mist-reopen","v":1,"type":"result","use":"tunnel","state":"yes"}"#,
            r#"{"t":"mist-reopen","t":"mist-reopen","v":1,"type":"request","use":"tunnel"}"#,
        ] {
            assert_eq!(parse(bad.as_bytes()), None, "{bad}");
        }
        assert_eq!(parse(&[b' '; MAX_BYTES + 1]), None);
    }
}
