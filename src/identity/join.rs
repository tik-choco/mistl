//! The joining side of pairing v2: this mistl becomes a `device` of another
//! mistl (its root). It keeps its own key; while joined it issues no `device`
//! grants of its own.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::Utc;
use mist_auth::grant::{self, Grant, Purpose, Relationship};
use mist_auth::state::StateStore;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::OnceCell;
use tracing::warn;

use super::pairing;
use crate::daemon::AppState;
use crate::net::RoomUse;

const FILE: &str = "root.json";
const LEFT: &str = "roots-left.json";
const RESEND: Duration = Duration::from_secs(3);
const TIMEOUT: Duration = Duration::from_secs(60);
/// `file-sign` and `agreement` are left out: a joined mistl cannot use them.
const JOINABLE: [Purpose; 5] = [
    Purpose::Chat,
    Purpose::Profile,
    Purpose::Ai,
    Purpose::Escrow,
    Purpose::Tunnel,
];
const DEFAULT: [Purpose; 4] = [
    Purpose::Chat,
    Purpose::Profile,
    Purpose::Ai,
    Purpose::Escrow,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Membership {
    v: u8,
    pub(crate) root: String,
    pub(crate) joined_at: i64,
}

/// Does not create the directory: reads must have no side effects.
fn file(name: &str) -> Result<PathBuf> {
    Ok(crate::config::data_dir()?.join("identity").join(name))
}

fn path() -> Result<PathBuf> {
    file(FILE)
}

fn load_from(path: &Path) -> Result<Option<Membership>> {
    let marker = crate::statefile::read_optional_json::<Membership>(path)
        .with_context(|| format!("identity/{FILE} is damaged"))?;
    if let Some(m) = &marker {
        ensure!(
            m.v == 1 && super::pubkey_from_did(&m.root).is_ok(),
            "identity/{FILE} is damaged or from a newer version"
        );
    }
    Ok(marker)
}

fn save_to(path: &Path, marker: &Membership) -> Result<()> {
    crate::statefile::write_private(path, &serde_json::to_vec_pretty(marker)?)
        .with_context(|| format!("writing identity/{FILE}"))
}

pub(crate) fn membership() -> Result<Option<Membership>> {
    load_from(&path()?)
}

fn can_issue_at(path: &Path) -> Result<()> {
    match load_from(path) {
        Ok(None) => Ok(()),
        Ok(Some(m)) => bail!(
            "this mistl is a device of {root}; do this on the root mistl {root} (or run `mistl key leave`)",
            root = m.root
        ),
        Err(error) => bail!("{error:#}; refusing to act as a root (see `mistl key leave`)"),
    }
}

/// Fails while this mistl is a device of another one, or may be.
pub(crate) fn ensure_can_issue() -> Result<()> {
    can_issue_at(&path()?)
}

/// This mistl took over from `root`, so it is not its device any more.
pub(super) fn root_replaced(root: &str) -> Result<()> {
    let path = path()?;
    if load_from(&path)?.is_some_and(|m| m.root == root) {
        std::fs::remove_file(&path).with_context(|| format!("removing identity/{FILE}"))?;
    }
    Ok(())
}

fn left_roots() -> Result<Vec<String>> {
    Ok(crate::statefile::read_optional_json(&file(LEFT)?)?.unwrap_or_default())
}

fn set_left(root: &str, left: bool) -> Result<()> {
    let mut roots = left_roots()?;
    roots.retain(|r| r != root);
    if left {
        roots.push(root.to_string());
    }
    crate::statefile::write_private(&file(LEFT)?, &serde_json::to_vec(&roots)?)
        .with_context(|| format!("writing identity/{LEFT}"))
}

/// Whether the user ran `key leave` on `root` and has not joined it again.
pub(crate) fn has_left(root: &str) -> bool {
    // An unreadable list counts as left.
    !matches!(left_roots(), Ok(roots) if !roots.iter().any(|r| r == root))
}

/// Adds `member_of` to a `key.did` or `key.state` response.
pub(crate) fn describe(response: &mut Value) {
    match membership() {
        Ok(Some(m)) => response["member_of"] = json!(m.root),
        Ok(None) => {}
        Err(error) => response["membership_error"] = json!(format!("{error:#}")),
    }
}

#[derive(Debug, Clone)]
enum Status {
    Waiting,
    Joined { root: String, uses: Vec<String> },
    Failed(String),
    Expired,
    Cancelled,
}

#[derive(Debug, Clone)]
struct Session {
    room: String,
    nonce: String,
    key: [u8; 32],
    uses: Vec<Purpose>,
    status: Status,
}

static SESSION: LazyLock<Mutex<Option<Session>>> = LazyLock::new(Mutex::default);
static HANDLER: OnceCell<()> = OnceCell::const_new();

fn session() -> MutexGuard<'static, Option<Session>> {
    SESSION.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Ends the waiting session of `room` with `status`. False if it is over.
fn finish(room: &str, status: Status) -> bool {
    match session().as_mut() {
        Some(s) if s.room == room && matches!(s.status, Status::Waiting) => {
            s.status = status;
            true
        }
        _ => false,
    }
}

async fn leave_room(room: &str) {
    if let Err(error) = crate::net::leave_room(RoomUse::Pairing, room).await {
        warn!(%error, "join: could not leave the pairing room");
    }
}

fn request(leaf: &str, nonce: &str, uses: &[Purpose], key: &[u8; 32]) -> Value {
    let uses: Vec<&str> = uses.iter().map(|p| p.as_str()).collect();
    let mut msg = json!({
        "v": 2, "type": pairing::WIRE_REQUEST, "leaf": leaf,
        "nonce": nonce, "app": "mistl", "use": uses,
    });
    msg["mac"] = json!(pairing::compute_mac(&msg, key));
    msg
}

/// `None`: not an authentic answer to our request; keep waiting. Otherwise all
/// grants are good, or the whole response is refused.
fn check_response(
    msg: &Value,
    key: &[u8; 32],
    nonce: &str,
    leaf: &str,
    requested: &[Purpose],
    now: i64,
) -> Option<Result<(String, Vec<Grant>)>> {
    let kind = msg.get("type")?.as_str()?;
    if ![pairing::WIRE_RESPONSE, pairing::WIRE_ERROR].contains(&kind)
        || !pairing::verify_mac(msg, key, msg.get("mac")?.as_str()?)
        || msg.get("v")?.as_u64() != Some(2)
        || msg.get("nonce")?.as_str()? != nonce
    {
        return None;
    }
    if kind == pairing::WIRE_ERROR {
        return Some(Err(anyhow!("the root mistl refused the request")));
    }
    Some(check_grants(&msg["grants"], leaf, requested, now))
}

fn check_grants(
    documents: &Value,
    leaf: &str,
    requested: &[Purpose],
    now: i64,
) -> Result<(String, Vec<Grant>)> {
    let documents = documents.as_array().context("the response has no grants")?;
    ensure!(
        !documents.is_empty() && documents.len() <= requested.len(),
        "unexpected number of grants"
    );
    let mut root: Option<String> = None;
    let mut seen = Vec::new();
    let mut grants = Vec::new();
    for document in documents {
        let grant = grant::check_shape(&serde_json::to_vec(document)?)
            .map_err(|reason| anyhow!("bad grant: {reason}"))?;
        let links = grant.links();
        let link = &links[0];
        ensure!(
            links.len() == 1 && link.relationship == Relationship::Device,
            "not a direct device grant"
        );
        ensure!(link.audience == leaf, "a grant is for another DID");
        ensure!(
            requested.contains(&link.purpose) && !seen.contains(&link.purpose),
            "a grant has a use that was not requested, or twice"
        );
        ensure!(
            link.nbf - 120_000 <= now && now < link.exp,
            "a grant is not valid now"
        );
        // Checks the signature.
        StateStore::default()
            .track_presented_grant(&grant, leaf, &[], now)
            .map_err(|reason| anyhow!("bad grant: {reason}"))?;
        let issuer = link.issuer.clone();
        ensure!(
            root.get_or_insert_with(|| issuer.clone()) == &issuer,
            "grants from different issuers"
        );
        seen.push(link.purpose);
        grants.push(grant);
    }
    Ok((root.context("no issuer")?, grants))
}

/// Devices that rely on this mistl as their root.
fn own_devices(own: &str) -> Result<Vec<String>> {
    let now = Utc::now().timestamp_millis();
    let mut devices = crate::auth_state::live_devices(own)?;
    devices.extend(
        super::grants::load()?
            .iter()
            .filter(|e| e.grant["iss"] == own && e.revoked_at.is_none())
            .filter_map(super::grants::Entry::view)
            .filter(|v| v.exp > now)
            .map(|v| v.aud.to_string()),
    );
    devices.sort_unstable();
    devices.dedup();
    Ok(devices)
}

/// What the user has to confirm before joining, if anything.
fn needs_confirm(devices: &[String], member_of: Option<&str>) -> Option<Value> {
    (!devices.is_empty() || member_of.is_some())
        .then(|| json!({ "status": "confirm", "devices": devices, "member_of": member_of }))
}

fn parse_uses(value: Option<&Value>) -> Result<Vec<Purpose>> {
    let uses = match value.filter(|v| !v.is_null()) {
        Some(value) => super::grants::parse_uses(Some(value))?,
        None => DEFAULT.to_vec(),
    };
    if let Some(bad) = uses.iter().find(|p| !JOINABLE.contains(p)) {
        bail!("a joined mistl cannot take the use {:?}", bad.as_str());
    }
    Ok(uses)
}

pub(super) async fn start(state: &Arc<AppState>, args: &Value) -> Result<Value> {
    let code = args["code"].as_str().context("missing `code`")?;
    let code = pairing::normalize_code(code).context("the pairing code must have 16 characters")?;
    let uses = parse_uses(args.get("uses"))?;
    let identity = super::current(state).await?;
    let member = membership().context("run `mistl key leave` first")?;
    let devices = own_devices(identity.did())?;
    if args["confirm"] != true
        && let Some(answer) = needs_confirm(&devices, member.as_ref().map(|m| m.root.as_str()))
    {
        return Ok(answer);
    }

    cancel().await;
    pairing::cancel().await;
    let room = pairing::room_id(&code);
    let key = pairing::mac_key(&code);
    let nonce = hex::encode(rand::random::<[u8; 16]>());
    crate::net::ensure_started(state, RoomUse::Pairing, room.clone())
        .await
        .context("join: joining the pairing room")?;
    let runtime = tokio::runtime::Handle::current();
    let handler_state = state.clone();
    HANDLER
        .get_or_init(|| async move { register_handler(handler_state, runtime) })
        .await;
    let message = serde_json::to_vec(&request(identity.did(), &nonce, &uses, &key))?;
    *session() = Some(Session {
        room: room.clone(),
        nonce: nonce.clone(),
        key,
        uses,
        status: Status::Waiting,
    });

    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        loop {
            let waiting = session()
                .as_ref()
                .is_some_and(|s| s.nonce == nonce && matches!(s.status, Status::Waiting));
            if !waiting {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            // Fails until the root is connected.
            let _ = crate::net::send_broadcast(&room, message.clone()).await;
            tokio::time::sleep(RESEND).await;
        }
        if finish(&room, Status::Expired) {
            leave_room(&room).await;
        }
    });
    Ok(json!({ "status": "waiting", "timeout_s": TIMEOUT.as_secs() }))
}

fn register_handler(state: Arc<AppState>, runtime: tokio::runtime::Handle) {
    crate::net::register_room_handler(move |event, room, _from, data| {
        if event != crate::net::EVENT_RAW {
            return;
        }
        let waiting = session()
            .as_ref()
            .is_some_and(|s| s.room == room && matches!(s.status, Status::Waiting));
        if !waiting {
            return;
        }
        let Ok(message) = serde_json::from_slice::<Value>(data) else {
            return;
        };
        let (state, room) = (state.clone(), room.to_string());
        runtime.spawn(async move { handle_response(&state, &room, message).await });
    });
}

async fn handle_response(state: &Arc<AppState>, room: &str, message: Value) {
    let Some(current) = session().clone().filter(|s| s.room == room) else {
        return;
    };
    let Ok(identity) = super::current(state).await else {
        return;
    };
    let now = Utc::now().timestamp_millis();
    let Some(checked) = check_response(
        &message,
        &current.key,
        &current.nonce,
        identity.did(),
        &current.uses,
        now,
    ) else {
        return;
    };
    {
        // Held while committing, so that a cancel cannot slip in between.
        let mut session = session();
        let Some(s) = session
            .as_mut()
            .filter(|s| s.nonce == current.nonce && matches!(s.status, Status::Waiting))
        else {
            return;
        };
        s.status = match checked.and_then(|(root, grants)| {
            commit(identity.did(), &root, &grants)?;
            let uses = grants
                .iter()
                .map(|g| g.links()[0].purpose.as_str().to_string())
                .collect();
            Ok(Status::Joined { root, uses })
        }) {
            Ok(status) => status,
            Err(error) => Status::Failed(format!("{error:#}")),
        };
    }
    leave_room(room).await;
}

/// The marker is written first: issuing is blocked from then on.
fn commit(own: &str, root: &str, grants: &[Grant]) -> Result<()> {
    ensure!(root != own, "that code belongs to this mistl");
    set_left(root, false)?;
    let path = path()?;
    let previous = load_from(&path)?;
    save_to(
        &path,
        &Membership {
            v: 1,
            root: root.to_string(),
            joined_at: Utc::now().timestamp_millis(),
        },
    )?;
    let old = previous.as_ref().map(|m| m.root.as_str());
    if let Err(error) = crate::authz::adopt_joined(own, grants, old) {
        match &previous {
            Some(marker) => save_to(&path, marker)?,
            None => std::fs::remove_file(&path)?,
        }
        return Err(error);
    }
    Ok(())
}

pub(super) async fn cancel() -> bool {
    let room = session()
        .as_ref()
        .filter(|s| matches!(s.status, Status::Waiting))
        .map(|s| s.room.clone());
    match room {
        Some(room) if finish(&room, Status::Cancelled) => {
            leave_room(&room).await;
            true
        }
        _ => false,
    }
}

pub(super) fn status_json() -> Value {
    match session().as_ref().map(|s| &s.status) {
        None => json!({ "status": "none" }),
        Some(Status::Waiting) => json!({ "status": "waiting" }),
        Some(Status::Joined { root, uses }) => {
            json!({ "status": "joined", "root": root, "uses": uses })
        }
        Some(Status::Failed(error)) => json!({ "status": "failed", "error": error }),
        Some(Status::Expired) => json!({ "status": "expired" }),
        Some(Status::Cancelled) => json!({ "status": "cancelled" }),
    }
}

/// `key.leave`. A damaged marker is removed too: the user asked for it.
pub(super) async fn leave() -> Result<Value> {
    cancel().await;
    let path = path()?;
    let root = match load_from(&path) {
        Ok(None) => bail!("this mistl has not joined another mistl"),
        Ok(Some(m)) => Some(m.root),
        Err(_) => None,
    };
    // Grants first: if this fails, the marker keeps blocking.
    if let Some(root) = &root {
        set_left(root, true)?;
    }
    let removed = crate::authz::forget_joined(root.as_deref())?;
    std::fs::remove_file(&path).with_context(|| format!("removing identity/{FILE}"))?;
    Ok(json!({ "left": root, "removed_grants": removed }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{Identity, for_test};

    const NOW: i64 = 1_000_000_000;
    const KEY: [u8; 32] = [3; 32];
    const NONCE: &str = "00112233445566778899aabbccddeeff";

    fn signed(mut msg: Value) -> Value {
        msg["mac"] = json!(pairing::compute_mac(&msg, &KEY));
        msg
    }

    fn response(grants: &[Grant]) -> Value {
        let grants: Vec<&Value> = grants.iter().map(Grant::as_json).collect();
        signed(json!({"v": 2, "type": pairing::WIRE_RESPONSE, "nonce": NONCE, "grants": grants}))
    }

    fn grant_for(root: &Identity, leaf: &str, purpose: Purpose) -> Grant {
        super::super::grants::issue(root, leaf, purpose, 3_600_000, NOW).unwrap()
    }

    fn check(msg: &Value, leaf: &str, uses: &[Purpose], now: i64) -> Option<Result<usize>> {
        check_response(msg, &KEY, NONCE, leaf, uses, now).map(|r| r.map(|(_, g)| g.len()))
    }

    #[test]
    fn round_trip_with_the_issuer() {
        let (root, leaf) = (for_test(), for_test());
        let ask = request(leaf.did(), NONCE, &DEFAULT, &KEY);
        let answer = pairing::answer(&root, &ask, &KEY, &JOINABLE, None, NOW)
            .unwrap()
            .unwrap();
        assert_eq!(answer.app, "mistl");
        let (issuer, grants) =
            check_response(&answer.response, &KEY, NONCE, leaf.did(), &DEFAULT, NOW)
                .unwrap()
                .unwrap();
        assert_eq!(issuer, root.did());
        assert_eq!(grants.len(), 4);
    }

    #[test]
    fn a_rejection_ends_the_join() {
        let (root, leaf) = (for_test(), for_test());
        let ask = request(leaf.did(), NONCE, &DEFAULT, &KEY);
        let refused = pairing::answer(&root, &ask, &KEY, &[Purpose::Tunnel], None, NOW);
        assert!(refused.unwrap().is_err());
        let error = pairing::rejection(&ask, &KEY);
        assert_eq!(error["code"], "rejected");
        let check = |nonce| check_response(&error, &KEY, nonce, leaf.did(), &DEFAULT, NOW);
        assert!(check(NONCE).unwrap().is_err());
        assert!(check("other").is_none());
    }

    #[test]
    fn unauthentic_responses_are_ignored() {
        let (root, leaf) = (for_test(), for_test());
        let good = response(&[grant_for(&root, leaf.did(), Purpose::Chat)]);
        let mut tampered = good.clone();
        tampered["grants"] = json!([]);
        assert!(check(&tampered, leaf.did(), &DEFAULT, NOW).is_none());
        let other = check_response(&good, &KEY, "ff", leaf.did(), &DEFAULT, NOW);
        assert!(other.is_none(), "another request");
        assert!(check(&good, leaf.did(), &DEFAULT, NOW).unwrap().is_ok());
    }

    #[test]
    fn one_bad_grant_refuses_the_response() {
        let (root, other, leaf) = (for_test(), for_test(), for_test());
        let chat = grant_for(&root, leaf.did(), Purpose::Chat);
        let refused = |grants: &[Grant], now| {
            check(&response(grants), leaf.did(), &DEFAULT, now)
                .unwrap()
                .is_err()
        };
        assert!(refused(
            &[grant_for(&root, other.did(), Purpose::Chat)],
            NOW
        ));
        let mixed = grant_for(&other, leaf.did(), Purpose::Ai);
        assert!(refused(&[chat.clone(), mixed], NOW));
        assert!(refused(
            &[grant_for(&root, leaf.did(), Purpose::Tunnel)],
            NOW
        ));
        assert!(refused(&[chat.clone(), chat.clone()], NOW));
        assert!(refused(std::slice::from_ref(&chat), NOW + 3_600_000));
        assert!(refused(&[], NOW));
    }

    #[test]
    fn a_joined_or_damaged_marker_blocks_issuing() {
        let path = std::env::temp_dir().join(format!(
            "mistl-root-{}.json",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        assert!(can_issue_at(&path).is_ok());
        let root = for_test().did().to_string();
        let marker = Membership {
            v: 1,
            root: root.clone(),
            joined_at: NOW,
        };
        save_to(&path, &marker).unwrap();
        assert!(can_issue_at(&path).unwrap_err().to_string().contains(&root));
        for damaged in ["{broken", r#"{"v":2,"root":"x","joined_at":0}"#] {
            std::fs::write(&path, damaged).unwrap();
            assert!(can_issue_at(&path).is_err());
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn existing_devices_or_root_need_confirmation() {
        assert!(needs_confirm(&[], None).is_none());
        let devices = vec!["did:key:a".to_string()];
        assert_eq!(
            needs_confirm(&devices, None).unwrap()["devices"][0],
            "did:key:a"
        );
        assert!(needs_confirm(&[], Some("did:key:r")).is_some());
    }

    #[test]
    fn tunnel_is_not_a_default() {
        assert!(!parse_uses(None).unwrap().contains(&Purpose::Tunnel));
        assert_eq!(
            parse_uses(Some(&json!(["tunnel"]))).unwrap(),
            [Purpose::Tunnel]
        );
        assert!(parse_uses(Some(&json!(["agreement"]))).is_err());
    }
}
