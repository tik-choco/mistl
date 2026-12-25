//! Pairing: mistl's (the delegation issuer's) side of "path A" from the DID
//! delegation spec -- a short-lived, code-derived mistlib room where a
//! browser app proves it knows a human-readable pairing code and receives a
//! signed root -> leaf delegation in return.
//!
//! Canonical spec (byte-exact, shared with mistai's TypeScript
//! implementation of the browser/requester side, `src/identity/pairing.ts`):
//! `protocol/docs/data-contracts/docs/did-delegation.md`, section
//! "経路A: ペアリング". This module only implements the issuer side; the
//! requester side lives in mistai.
//!
//! One pairing session exists at a time per daemon ([`SESSION`]): starting a
//! new one cancels/replaces whatever was running. A session is a one-shot --
//! once it has issued grants it answers no other request, repeats its response
//! for a few seconds and leaves the room, and an idle session auto-expires
//! (leaving its room) once its timeout elapses.

use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use hmac::{Hmac, Mac};
use rand::RngCore;
use rand::rngs::OsRng;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;
use tracing::warn;

use crate::daemon::AppState;
use crate::net::RoomUse;

use mist_auth::grant::{Grant, Purpose};
use mist_auth::state::DeviceKind;

use super::grants;

/// Crockford base32 minus the visually-confusable `I`, `L`, `O`, `U` --
/// the spec's pairing-code alphabet.
const CODE_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CODE_LEN: usize = 16;
/// Extra sends of a reply, one per second.
const RESPONSE_REPEATS: usize = 4;

pub(super) const WIRE_REQUEST: &str = "tc-did-pair:request";
pub(super) const WIRE_RESPONSE: &str = "tc-did-pair:response";
pub(super) const WIRE_ERROR: &str = "tc-did-pair:error";

/// One pairing attempt's lifecycle, as tracked by [`SESSION`].
#[derive(Debug, Clone)]
pub enum PairingStatus {
    /// Joined the room, waiting for a `tc-did-pair:request`.
    Waiting,
    /// Grants were issued and broadcast; the room has been left.
    Issued {
        grants: Vec<Value>,
        leaf: String,
        app: String,
    },
    /// The session's timeout elapsed with no valid request.
    Expired,
    /// Superseded by a new `key.pair.start`, or explicitly cancelled.
    Cancelled,
}

/// Snapshot of the single in-flight (or just-finished) pairing session.
#[derive(Debug, Clone)]
pub struct PairingSession {
    pub code: String,
    pub room: String,
    /// Uses the user allows the paired browser to be granted.
    pub uses: Vec<Purpose>,
    /// Grant lifetime; `None` takes each use's default.
    pub ttl: Option<Duration>,
    pub started_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub status: PairingStatus,
}

/// The process's single pairing session, if any -- see the module doc for
/// why only one is ever live at a time.
static SESSION: LazyLock<Mutex<Option<PairingSession>>> = LazyLock::new(|| Mutex::new(None));

/// Guards one-time [`register_handler`] registration. mistlib's room-handler
/// registry (`crate::net::register_room_handler`) has no unregister, so we
/// register exactly once per process and let the handler consult the live
/// [`SESSION`] on every event, rather than registering fresh per session.
static HANDLER_REGISTERED: OnceCell<()> = OnceCell::const_new();

/// Generate a fresh 16-character pairing code from 16 cryptographically
/// random bytes, one alphabet character per byte via `alphabet[byte & 0x1f]`
/// (32 divides 256 evenly, so this is uniform -- 80 bits of entropy).
fn generate_code() -> String {
    let mut bytes = [0u8; CODE_LEN];
    OsRng.fill_bytes(&mut bytes);
    bytes
        .iter()
        .map(|b| CODE_ALPHABET[(b & 0x1f) as usize] as char)
        .collect()
}

/// Format a normalized 16-character code for display: `XXXX-XXXX-XXXX-XXXX`.
/// The hyphens are display-only -- [`normalize_code`] strips them back out.
pub(super) fn format_code(code: &str) -> String {
    code.as_bytes()
        .chunks(4)
        .map(|chunk| std::str::from_utf8(chunk).unwrap_or(""))
        .collect::<Vec<_>>()
        .join("-")
}

/// Normalize user-entered pairing code input per the spec: uppercase, map
/// `I`/`L` -> `1` and `O` -> `0`, then drop everything outside the alphabet
/// (hyphens, spaces, `U`, ...). Returns `None` unless the result is exactly
/// 16 characters.
pub fn normalize_code(input: &str) -> Option<String> {
    let mut result = String::with_capacity(CODE_LEN);
    for ch in input.chars() {
        if !ch.is_ascii_alphanumeric() {
            continue;
        }
        let mapped = match ch.to_ascii_uppercase() {
            'I' | 'L' => '1',
            'O' => '0',
            other => other,
        };
        if CODE_ALPHABET.contains(&(mapped as u8)) {
            result.push(mapped);
        }
    }
    (result.chars().count() == CODE_LEN).then_some(result)
}

/// Derive the mistlib room id from a normalized 16-char code:
/// `"tc-did-pair-" + hexLower(sha256("tc-did-pair-v1|room|" + code))[..32]`.
pub fn room_id(code: &str) -> String {
    let digest = Sha256::digest(format!("tc-did-pair-v1|room|{code}").as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("tc-did-pair-{}", &hex[..32])
}

/// Derive the HMAC key from a normalized 16-char code:
/// `sha256("tc-did-pair-v1|mac|" + code)`, raw 32 bytes.
pub fn mac_key(code: &str) -> [u8; 32] {
    Sha256::digest(format!("tc-did-pair-v1|mac|{code}").as_bytes()).into()
}

/// `base64url_nopad(HMAC-SHA256(key, utf8(stableStringify(msg minus "mac"))))`
/// -- the spec's message authentication for both directions of the pairing
/// protocol.
pub(super) fn compute_mac(msg: &Value, key: &[u8; 32]) -> String {
    URL_SAFE_NO_PAD.encode(mac_for(msg, key).finalize().into_bytes())
}

fn mac_for(msg: &Value, key: &[u8; 32]) -> Hmac<Sha256> {
    let mut map = msg.as_object().cloned().unwrap_or_default();
    map.remove("mac");
    let payload = crate::wiresign::stable_stringify(&Value::Object(map));
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC-SHA256 accepts any key length");
    mac.update(payload.as_bytes());
    mac
}

/// Constant-time check that `claimed` (base64url, no padding) is the MAC of
/// `msg` under `key`.
pub(super) fn verify_mac(msg: &Value, key: &[u8; 32], claimed: &str) -> bool {
    match URL_SAFE_NO_PAD.decode(claimed) {
        Ok(bytes) => mac_for(msg, key).verify_slice(&bytes).is_ok(),
        Err(_) => false,
    }
}

/// `key.pair.start`: begin a new pairing session, replacing (and, if it was
/// still waiting, leaving the room of) whatever session was previously
/// running. Joins the code-derived room and ensures the response handler is
/// registered (idempotent -- see [`HANDLER_REGISTERED`]).
pub(super) async fn start_pairing(
    state: &Arc<AppState>,
    uses: Vec<Purpose>,
    ttl: Option<Duration>,
    timeout: Duration,
) -> Result<(String, String, DateTime<Utc>)> {
    super::join::ensure_can_issue()?;
    leave_waiting_session_room().await;

    let code = generate_code();
    let room = room_id(&code);
    crate::net::ensure_started(state, RoomUse::Pairing, room.clone())
        .await
        .context("pairing: joining pairing room")?;
    ensure_handler_registered(state.clone()).await;

    let started_at = Utc::now();
    let expires_at = started_at + timeout;
    {
        let mut session = SESSION.lock().expect("pairing session lock poisoned");
        *session = Some(PairingSession {
            code: code.clone(),
            room: room.clone(),
            uses,
            ttl,
            started_at,
            expires_at,
            status: PairingStatus::Waiting,
        });
    }

    // Auto-expire: if nothing has claimed the code by `timeout`, stop
    // waiting and release the room so it doesn't linger forever.
    let expire_room = room.clone();
    let sleep_for = timeout
        .to_std()
        .unwrap_or(std::time::Duration::from_secs(300));
    tokio::spawn(async move {
        tokio::time::sleep(sleep_for).await;
        expire_session(&expire_room).await;
    });

    Ok((code, room, expires_at))
}

/// If the current session is still `Waiting`, leave its room. Shared by
/// [`start_pairing`] (replacing an old session) and [`cancel`].
async fn leave_waiting_session_room() {
    let room = {
        let session = SESSION.lock().expect("pairing session lock poisoned");
        session
            .as_ref()
            .filter(|s| matches!(s.status, PairingStatus::Waiting))
            .map(|s| s.room.clone())
    };
    if let Some(room) = room
        && let Err(err) = crate::net::leave_room(RoomUse::Pairing, &room).await
    {
        warn!(%err, room, "pairing: failed to leave room while replacing/cancelling a session");
    }
}

/// Fired [`start_pairing`]'s timeout for `room`: if the session is still
/// waiting *and still pointed at this room* (a later session may already
/// have replaced it), mark it expired and leave.
async fn expire_session(room: &str) {
    let should_leave = {
        let mut session = SESSION.lock().expect("pairing session lock poisoned");
        match session.as_mut() {
            Some(s) if s.room == room && matches!(s.status, PairingStatus::Waiting) => {
                s.status = PairingStatus::Expired;
                true
            }
            _ => false,
        }
    };
    if should_leave && let Err(err) = crate::net::leave_room(RoomUse::Pairing, room).await {
        warn!(%err, room, "pairing: failed to leave room after session timeout");
    }
}

/// `key.pair.cancel`: cancel the session if it's still waiting. Returns
/// whether there was one to cancel.
pub(super) async fn cancel() -> bool {
    let room = {
        let mut session = SESSION.lock().expect("pairing session lock poisoned");
        match session.as_mut() {
            Some(s) if matches!(s.status, PairingStatus::Waiting) => {
                s.status = PairingStatus::Cancelled;
                Some(s.room.clone())
            }
            _ => None,
        }
    };
    let Some(room) = room else {
        return false;
    };
    if let Err(err) = crate::net::leave_room(RoomUse::Pairing, &room).await {
        warn!(%err, room, "pairing: failed to leave room on cancel");
    }
    true
}

/// `key.pair.status` response: `{status, code?, leaf?, app?, delegation?,
/// expires_at?}`.
pub(super) fn status_json() -> Value {
    let session = SESSION.lock().expect("pairing session lock poisoned");
    let Some(session) = session.as_ref() else {
        return json!({ "status": "none" });
    };
    match &session.status {
        PairingStatus::Waiting => json!({
            "status": "waiting",
            "code": session.code,
            "started_at": session.started_at.to_rfc3339_opts(SecondsFormat::Millis, true),
            "expires_at": session.expires_at.to_rfc3339_opts(SecondsFormat::Millis, true),
        }),
        PairingStatus::Issued { grants, leaf, app } => json!({
            "status": "issued",
            "leaf": leaf,
            "app": app,
            "grants": grants,
        }),
        PairingStatus::Expired => json!({ "status": "expired" }),
        PairingStatus::Cancelled => json!({ "status": "cancelled" }),
    }
}

/// Register the room-event handler exactly once for the process lifetime.
async fn ensure_handler_registered(state: Arc<AppState>) {
    let runtime = tokio::runtime::Handle::current();
    HANDLER_REGISTERED
        .get_or_init(|| async move {
            register_handler(state, runtime);
        })
        .await;
}

/// The one-time-registered room handler: cheap synchronous filtering here
/// (mistlib's own dispatch thread, not tokio), full request handling
/// spawned onto the captured `runtime`. Always re-checks the *current*
/// [`SESSION`] rather than closing over one session's details, since this
/// registration outlives any single pairing attempt.
fn register_handler(state: Arc<AppState>, runtime: tokio::runtime::Handle) {
    crate::net::register_room_handler(move |event_type, evt_room, _from_id, data| {
        if event_type != crate::net::EVENT_RAW {
            return;
        }
        if !is_waiting(evt_room) {
            return;
        }
        let Ok(value) = serde_json::from_slice::<Value>(data) else {
            return; // not JSON; not ours
        };
        if value.get("type").and_then(Value::as_str) != Some(WIRE_REQUEST) {
            return; // some other traffic in the room; ignore
        }

        let room = evt_room.to_string();
        let state = state.clone();
        runtime.spawn(async move {
            handle_pair_request(&state, &room, value).await;
        });
    });
}

/// A verified request and what it gets.
pub(super) struct Answer {
    leaf: String,
    pub(super) app: String,
    grants: Vec<Grant>,
    pub(super) response: Value,
}

/// Checks a `tc-did-pair:request` (MAC first, so only a holder of the code
/// learns anything) and grants the requested uses that the user allowed.
/// `None`: not a request from a code holder, so say nothing. `Err`: a proper
/// request that gets no grant.
pub(super) fn answer(
    identity: &super::Identity,
    msg: &Value,
    key: &[u8; 32],
    allowed: &[Purpose],
    ttl: Option<Duration>,
    now: i64,
) -> Option<Result<Answer>> {
    let mac = msg.get("mac")?.as_str()?;
    if !verify_mac(msg, key, mac) || msg.get("v")?.as_u64() != Some(2) {
        return None;
    }
    let leaf = msg.get("leaf")?.as_str()?;
    let nonce = msg.get("nonce")?.as_str()?;
    let names = msg.get("use")?.as_array()?;
    if mist_auth::did::verifying_key(leaf).is_err() || !names.iter().any(Value::is_string) {
        return None;
    }
    let mut uses: Vec<Purpose> = Vec::new();
    for name in names {
        if let Some(purpose) = name.as_str().and_then(|n| n.parse().ok())
            && allowed.contains(&purpose)
            && !uses.contains(&purpose)
        {
            uses.push(purpose);
        }
    }
    if uses.is_empty() {
        return Some(Err(anyhow!("none of the requested uses is allowed")));
    }
    let grants = match grants::issue_all(identity, leaf, &uses, ttl, now) {
        Ok(grants) => grants,
        Err(err) => return Some(Err(err)),
    };
    let documents: Vec<&Value> = grants.iter().map(Grant::as_json).collect();
    let mut response = json!({
        "v": 2,
        "type": WIRE_RESPONSE,
        "nonce": nonce,
        "grants": documents,
    });
    response["mac"] = json!(compute_mac(&response, key));
    let app = msg.get("app").and_then(Value::as_str).unwrap_or("unknown");
    Some(Ok(Answer {
        leaf: leaf.to_string(),
        app: app.to_string(),
        grants,
        response,
    }))
}

/// The `rejected` reply to a request that [`answer`] found authentic.
pub(super) fn rejection(msg: &Value, key: &[u8; 32]) -> Value {
    let mut error = json!({
        "v": 2,
        "type": WIRE_ERROR,
        "nonce": msg["nonce"],
        "code": "rejected",
        "message": "no grant was issued",
    });
    error["mac"] = json!(compute_mac(&error, key));
    error
}

/// Sends the reply again a few times, as a broadcast can be lost. `resend`
/// is asked before each one.
async fn repeat(room: &str, bytes: Vec<u8>, resend: impl Fn() -> bool) {
    for _ in 0..RESPONSE_REPEATS {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        if !resend() {
            return;
        }
        let _ = crate::net::send_broadcast(room, bytes.clone()).await;
    }
}

fn is_waiting(room: &str) -> bool {
    let session = SESSION.lock().expect("pairing session lock poisoned");
    matches!(session.as_ref(), Some(s) if s.room == room && matches!(s.status, PairingStatus::Waiting))
}

/// Tells the requester that it gets nothing. The code stays valid, so the
/// user can ask again with other uses until it expires.
async fn reject(room: &str, msg: &Value, key: &[u8; 32]) {
    let bytes = rejection(msg, key).to_string().into_bytes();
    if let Err(err) = crate::net::send_broadcast(room, bytes.clone()).await {
        warn!(%err, room, "pairing: failed to broadcast the rejection");
    }
    let room = room.to_string();
    tokio::spawn(async move { repeat(&room, bytes, || is_waiting(&room)).await });
}

/// Handle one `tc-did-pair:request`. One without a valid MAC or shape is
/// dropped silently; one that gets no grant is told `rejected`.
async fn handle_pair_request(state: &Arc<AppState>, room: &str, msg: Value) {
    // One at a time: a repeated request must not be granted twice.
    static ANSWERING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _answering = ANSWERING.lock().await;
    let (code, uses, ttl) = {
        let session = SESSION.lock().expect("pairing session lock poisoned");
        match session.as_ref() {
            Some(s) if s.room == room && matches!(s.status, PairingStatus::Waiting) => {
                (s.code.clone(), s.uses.clone(), s.ttl)
            }
            _ => return,
        }
    };

    let identity = match super::current(state).await {
        Ok(identity) => identity,
        Err(err) => {
            warn!(%err, "pairing: failed to load the local identity while handling a pair request");
            return;
        }
    };
    let now = Utc::now().timestamp_millis();
    let key = mac_key(&code);
    let Some(answered) = answer(&identity, &msg, &key, &uses, ttl, now) else {
        return;
    };
    let Answer {
        leaf,
        app,
        grants,
        response,
    } = match super::join::ensure_can_issue().and(answered) {
        Ok(answer) => answer,
        Err(err) => {
            warn!(%err, "pairing: refused");
            return reject(room, &msg, &key).await;
        }
    };
    // The request has no field for the kind: `app` is the device's own claim,
    // used for display only.
    let kind = if app == "mistl" {
        DeviceKind::Native
    } else {
        DeviceKind::Browser
    };
    // Recorded before sending: a grant that cannot be kept is not handed out.
    if let Err(err) = grants::commit(&identity, &leaf, &grants, ttl.is_some(), kind) {
        warn!(%err, "pairing: could not record the grants");
        return reject(room, &msg, &key).await;
    }

    let bytes = match serde_json::to_vec(&response) {
        Ok(bytes) => bytes,
        Err(err) => {
            warn!(%err, "pairing: failed to serialize the pair response");
            return;
        }
    };
    if let Err(err) = crate::net::send_broadcast(room, bytes.clone()).await {
        warn!(%err, room, "pairing: failed to broadcast the pair response");
        return;
    }

    // One-shot: the code is now spent. Leaving at once can drop the response,
    // so it is repeated first.
    let spent = room.to_string();
    tokio::spawn(async move {
        repeat(&spent, bytes, || true).await;
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        if let Err(err) = crate::net::leave_room(RoomUse::Pairing, &spent).await {
            warn!(%err, room = spent, "pairing: failed to leave room after issuing grants");
        }
    });
    {
        let mut session = SESSION.lock().expect("pairing session lock poisoned");
        if let Some(s) = session.as_mut()
            && s.room == room
        {
            s.status = PairingStatus::Issued {
                grants: grants.iter().map(|g| g.as_json().clone()).collect(),
                leaf,
                app,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One pass over `normalize_code`'s whole character-mapping loop. The
    /// cases that carry real intent: `I`/`L` fold to `1` and `O` to `0`
    /// (confusable glyphs a user may mistype off a screen), while `U` has no
    /// remapping -- it is deliberately outside the alphabet, so it is simply
    /// dropped like any other out-of-alphabet character.
    #[test]
    fn normalize_code_maps_confusable_glyphs_and_drops_everything_else() {
        let accepted = [
            ("abcd-1234-efgh-5678", "ABCD1234EFGH5678"),
            ("ABCD-1234-EFGH-5678", "ABCD1234EFGH5678"),
            ("AB CD-12*34#EFGH$5678", "ABCD1234EFGH5678"),
            ("ABCD1234EFGH567U8", "ABCD1234EFGH5678"),
            ("IIIIIIIIIIIIIIII", "1111111111111111"),
            ("llllllllllllllll", "1111111111111111"),
            ("oooooooooooooooo", "0000000000000000"),
        ];
        for (input, expected) in accepted {
            assert_eq!(
                normalize_code(input),
                Some(expected.to_string()),
                "input: {input:?}"
            );
        }

        // Length is checked after normalization, so a too-short, too-long or
        // empty code is rejected outright rather than padded or truncated.
        for input in ["ABCD1234", "ABCD1234EFGH5678ABCD1234", ""] {
            assert_eq!(normalize_code(input), None, "input: {input:?}");
        }
    }

    #[test]
    fn grants_only_requested_and_allowed_uses() {
        let (root, leaf) = (crate::identity::for_test(), crate::identity::for_test());
        let key = [7u8; 32];
        let ask = |v: u8, uses: &[&str]| {
            let mut msg = json!({ "v": v, "type": WIRE_REQUEST, "leaf": leaf.did(),
                "nonce": "n", "app": "test", "use": uses });
            msg["mac"] = json!(compute_mac(&msg, &key));
            answer(
                &root,
                &msg,
                &key,
                &mist_auth::grant::BROWSER_DEFAULT,
                None,
                0,
            )
        };
        let got = ask(2, &["chat", "tunnel", "chat", "nope", "ai"])
            .unwrap()
            .unwrap();
        let uses: Vec<&Value> = got.grants.iter().map(|g| &g.as_json()["use"]).collect();
        assert_eq!(uses, ["chat", "ai"]);
        assert_eq!(got.response["v"], 2);
        assert_eq!(got.response["grants"][0]["iss"], root.did());
        assert_eq!(got.response["grants"][0]["aud"], leaf.did());
        assert!(got.response.get("delegation").is_none());
        // Authentic but nothing to issue: refused. Anything else: silence.
        assert!(ask(2, &["tunnel"]).unwrap().is_err());
        assert!(ask(2, &["nope"]).unwrap().is_err());
        assert!(ask(2, &[]).is_none());
        assert!(ask(1, &["chat"]).is_none());
    }

    #[test]
    fn format_code_inserts_hyphens_every_four_chars() {
        assert_eq!(format_code("ABCD1234EFGH5678"), "ABCD-1234-EFGH-5678");
    }

    #[test]
    fn compute_mac_excludes_the_mac_field_itself() {
        let key = [7u8; 32];
        let without_mac = json!({ "v": 1, "type": "tc-did-pair:request", "leaf": "did:key:zabc" });
        let mut with_mac = without_mac.clone();
        with_mac["mac"] = json!("whatever-was-here-before");

        assert_eq!(
            compute_mac(&without_mac, &key),
            compute_mac(&with_mac, &key)
        );
    }

    #[test]
    fn verify_mac_accepts_only_the_exact_mac() {
        let key = [7u8; 32];
        let mut msg = json!({ "v": 1, "leaf": "did:key:zabc" });
        let good = compute_mac(&msg, &key);
        assert!(verify_mac(&msg, &key, &good));
        assert!(!verify_mac(&msg, &key, "not-base64!"));
        assert!(!verify_mac(&msg, &key, &good[..good.len() - 2]));
        assert!(!verify_mac(&msg, &[8u8; 32], &good));
        msg["leaf"] = json!("did:key:zdef");
        assert!(!verify_mac(&msg, &key, &good));
    }

    #[test]
    fn compute_mac_changes_when_a_real_field_changes() {
        let key = [7u8; 32];
        let a = json!({ "v": 1, "leaf": "did:key:zabc" });
        let b = json!({ "v": 1, "leaf": "did:key:zdef" });
        assert_ne!(compute_mac(&a, &key), compute_mac(&b, &key));
    }

    // ---- cross-implementation vectors ----
    //
    // Shared with mistai's TypeScript pairing implementation
    // (`src/identity/pairing.ts`): both sides derive room_id/mac_key from a
    // code via the same sha256-based formulas in did-delegation.md's "導出"
    // section, so a fixed code must produce byte-identical results on both
    // sides. Computed directly from the spec's formulas (not from a
    // from-memory reimplementation):
    //   sha256("tc-did-pair-v1|room|ABCD1234EFGH5678")[..32 hex chars]
    //   sha256("tc-did-pair-v1|mac|ABCD1234EFGH5678") (raw 32 bytes, shown as hex)

    const VECTOR_CODE: &str = "ABCD1234EFGH5678";
    const VECTOR_ROOM_ID: &str = "tc-did-pair-fb3be94907ec90a4adc84818e0c9a83b";
    const VECTOR_MAC_KEY_HEX: &str =
        "daed3202538854e2ee9460abb19fc207a7ba95be8a6d23dcf402fe42617429ef";

    #[test]
    fn room_id_matches_cross_implementation_vector() {
        assert_eq!(room_id(VECTOR_CODE), VECTOR_ROOM_ID);
    }

    #[test]
    fn mac_key_matches_cross_implementation_vector() {
        let key = mac_key(VECTOR_CODE);
        let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, VECTOR_MAC_KEY_HEX);
    }
}
