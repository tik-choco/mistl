//! Device-authenticated requests on the AI API listener.

use reqwest::StatusCode;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use uuid::Uuid;

use super::*;

pub(crate) const PREFIX: &str = "/companion/v1/";
pub(crate) const BODY_LIMIT: usize = 16 * 1024;
const MAX_CHARS: usize = 4000;
const LINK_CHECK: Duration = Duration::from_secs(1);

pub(crate) struct Error {
    pub status: StatusCode,
    code: &'static str,
    message: &'static str,
    state: Option<Value>,
}

impl Error {
    pub(crate) fn body(&self) -> Value {
        let mut body = json!({"error":{"code":self.code, "message":self.message}});
        if let Some(state) = &self.state {
            body["state"] = state.clone();
        }
        body
    }

    pub(crate) fn invalid() -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Invalid Companion API request",
        )
    }

    pub(crate) fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "A valid device token is required",
        )
    }

    pub(crate) fn not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "not_found",
            "No such Companion API path or object",
        )
    }

    pub(crate) fn forbidden() -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", "Origin not allowed")
    }

    pub(crate) fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Companion state is unavailable",
        )
    }

    fn new(status: StatusCode, code: &'static str, message: &'static str) -> Self {
        Self {
            status,
            code,
            message,
            state: None,
        }
    }
}

impl From<anyhow::Error> for Error {
    fn from(_: anyhow::Error) -> Self {
        Self::internal()
    }
}

type Reply = Result<Value, Error>;

#[derive(Clone)]
pub(crate) struct Session {
    companion: String,
    device: String,
    digest: String,
    vm_id: String,
}

impl Session {
    fn device<'a>(&self, saved: &'a Saved) -> Option<&'a Device> {
        let device = saved
            .companions
            .get(&self.companion)?
            .devices
            .get(&self.device)?;
        ct_eq(device.token_hash.as_bytes(), self.digest.as_bytes()).then_some(device)
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum ControlAction {
    Take {
        #[serde(default)]
        force: bool,
    },
    Release {},
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Move {
    version: u64,
    spot: Spot,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Prepare {
    version: u64,
    memo: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirm {
    version: u64,
    id: String,
    digest: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ById {
    version: u64,
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Conversation {
    version: u64,
    id: String,
    text: String,
}

enum Operation {
    Control(ControlAction),
    Move(Move),
    Prepare(Prepare),
    Confirm(Confirm),
    Cancel(ById),
    Open(ById),
    Conversation(Conversation),
}

impl Operation {
    fn version(&self) -> Option<u64> {
        match self {
            Self::Control(_) => None,
            Self::Move(body) => Some(body.version),
            Self::Prepare(body) => Some(body.version),
            Self::Confirm(body) => Some(body.version),
            Self::Cancel(body) | Self::Open(body) => Some(body.version),
            Self::Conversation(body) => Some(body.version),
        }
    }
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, Error> {
    serde_json::from_slice(bytes).map_err(|_| Error::invalid())
}

/// Waits for a version other than `after`, or for a link other than `live` if given.
pub(crate) struct Poll {
    pub after: u64,
    pub wait: Duration,
    pub live: Option<bool>,
}

pub(crate) enum Request<'a> {
    State(Option<Poll>),
    Post(&'a str),
}

impl<'a> Request<'a> {
    pub(crate) fn parse(method: &str, path: &'a str) -> Result<Self, Error> {
        let (path, query) = path
            .split_once('?')
            .map_or((path, None), |(p, q)| (p, Some(q)));
        let route = path.strip_prefix(PREFIX).ok_or_else(Error::not_found)?;
        if method == "GET" && route == "state" {
            let mut after = None;
            let mut wait = None;
            let mut live = None;
            for (key, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
                let number = || value.parse::<u64>().map_err(|_| Error::invalid());
                match (key.as_ref(), value.as_ref()) {
                    ("after", _) if after.is_none() => after = Some(number()?),
                    ("wait", _) if wait.is_none() => {
                        wait = Some(Duration::from_secs(number()?.min(25)));
                    }
                    ("link", "live") if live.is_none() => live = Some(true),
                    ("link", "request_only") if live.is_none() => live = Some(false),
                    _ => return Err(Error::invalid()),
                }
            }
            return Ok(Self::State(after.zip(wait).map(|(after, wait)| Poll {
                after,
                wait,
                live,
            })));
        }
        if method == "POST"
            && matches!(
                route,
                "control"
                    | "spot"
                    | "errand"
                    | "errand/confirm"
                    | "errand/cancel"
                    | "envelope/open"
                    | "conversation"
            )
        {
            if query.is_some_and(|q| !q.is_empty()) {
                return Err(Error::invalid());
            }
            return Ok(Self::Post(route));
        }
        Err(Error::not_found())
    }
}

impl Service {
    pub(crate) async fn authenticate(&self, token: &str) -> Result<Session, Error> {
        if !token.strip_prefix("mcd_").is_some_and(|suffix| {
            suffix.len() == 64 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
        }) {
            return Err(Error::unauthorized());
        }
        let digest = hash(token);
        let saved = self.saved.lock().await;
        for c in saved.companions.values() {
            for d in c.devices.values() {
                if ct_eq(d.token_hash.as_bytes(), digest.as_bytes()) {
                    return Ok(Session {
                        companion: c.id.clone(),
                        device: d.id.clone(),
                        digest,
                        vm_id: c.vm_id.clone(),
                    });
                }
            }
        }
        Err(Error::unauthorized())
    }

    pub(crate) async fn http_post(
        self: &Arc<Self>,
        session: Session,
        route: &str,
        bytes: &[u8],
        app: &AppState,
    ) -> Reply {
        let link = vm::companion_link(&self.dir, &session.vm_id, app.network.permitted()).await;
        self.post_with_link(session, route, bytes, link).await
    }

    pub(super) async fn post_with_link(
        self: &Arc<Self>,
        session: Session,
        route: &str,
        bytes: &[u8],
        link: CompanionLink,
    ) -> Reply {
        let operation = match route {
            "control" => Operation::Control(decode(bytes)?),
            "spot" => Operation::Move(decode(bytes)?),
            "errand" => Operation::Prepare(decode(bytes)?),
            "errand/confirm" => Operation::Confirm(decode(bytes)?),
            "errand/cancel" => Operation::Cancel(decode(bytes)?),
            "envelope/open" => Operation::Open(decode(bytes)?),
            "conversation" => Operation::Conversation(decode(bytes)?),
            _ => return Err(Error::not_found()),
        };
        self.mutate(session, operation, link).await
    }

    pub(crate) async fn http_state(
        self: &Arc<Self>,
        session: Session,
        poll: Option<Poll>,
        app: &AppState,
    ) -> Reply {
        let link = || vm::companion_link(&self.dir, &session.vm_id, app.network.permitted());
        self.state_with_link(&session, poll, link).await
    }

    pub(super) async fn state_with_link<F: Future<Output = CompanionLink>>(
        self: &Arc<Self>,
        session: &Session,
        poll: Option<Poll>,
        link: impl Fn() -> F,
    ) -> Reply {
        let mut changes = self.changed.subscribe();
        let mut board_changes = self.board.changes();
        let end = Instant::now() + poll.as_ref().map_or(Duration::ZERO, |p| p.wait);
        let mut first = None;
        loop {
            let guest = link().await;
            let first = *first.get_or_insert(guest);
            let caller = session.clone();
            let (state, version, next_timeout) = self
                .with(move |s, saved, board| {
                    caller.device(saved).ok_or_else(Error::unauthorized)?;
                    let now = now_ms();
                    s.reconcile(saved, board, &caller.companion, now)?;
                    let c = &saved.companions[&caller.companion];
                    let turn_timeout =
                        c.conversation
                            .last()
                            .filter(|t| t.state.active())
                            .map(|turn| {
                                Instant::now()
                                    + Duration::from_millis(
                                        (turn.created_ms + TURN_MS).saturating_sub(now),
                                    )
                            });
                    let device = &c.devices[&caller.device];
                    Ok::<_, Error>((c.view(device, now, &guest), c.version, turn_timeout))
                })
                .await??;
            let unchanged = poll.as_ref().is_some_and(|p| {
                p.after == version
                    && guest == first
                    && p.live
                        .is_none_or(|live| live == (guest == CompanionLink::Live))
            });
            if !unchanged || Instant::now() >= end {
                return Ok(state);
            }
            // The link is computed, so nothing announces its changes.
            let link_change = async {
                while link().await == guest {
                    sleep(LINK_CHECK).await;
                }
            };
            tokio::select! {
                _ = changes.changed() => {}
                _ = board_changes.changed() => {}
                _ = link_change => {}
                _ = sleep_until(next_timeout.map_or(end, |timeout| timeout.min(end))) => {}
            }
        }
    }

    async fn mutate(
        self: &Arc<Self>,
        session: Session,
        operation: Operation,
        link: CompanionLink,
    ) -> Reply {
        self.with(move |s, saved, board| {
            session.device(saved).ok_or_else(Error::unauthorized)?;
            let now = now_ms();
            let id = &session.companion;
            s.reconcile(saved, board, id, now)?;
            let current = &saved.companions[id];
            let device = &current.devices[&session.device];
            let state = || current.view(device, now, &link);
            let conflict = |code, message| Error {
                status: StatusCode::CONFLICT,
                code,
                message,
                state: Some(state()),
            };
            let held = current.holder(now).map(|(d, _)| d.id.as_str());
            let yours = held == Some(device.id.as_str());

            let repeat = match &operation {
                Operation::Move(body) => current.spot == body.spot,
                Operation::Confirm(body) => current.errand.as_ref().is_some_and(|e| {
                    e.id == body.id && e.preview.digest == body.digest && e.confirmed_ms.is_some()
                }),
                Operation::Open(body) => current
                    .envelope
                    .as_ref()
                    .is_some_and(|e| e.id == body.id && e.opened),
                Operation::Conversation(body) => known_turn(current, body) == Some(true),
                _ => false,
            };
            if repeat {
                return Ok(state());
            }
            let control_required =
                || conflict("control_required", "This device does not have control");
            if let Some(version) = operation.version() {
                if !yours {
                    return Err(control_required());
                }
                if version != current.version {
                    return Err(conflict("version_conflict", "The companion state changed"));
                }
            }

            let mut next = current.clone();
            let mut post_task = false;
            let mut bump = true;
            let shared = || conflict("channel_shared", "The Board channel has been shared");
            let errand_active = || {
                conflict(
                    "errand_active",
                    "The current errand cannot be replaced or canceled yet",
                )
            };
            match operation {
                Operation::Control(ControlAction::Take { force }) => {
                    if held.is_some() && !yours && !force {
                        return Err(conflict("control_held", "Another device has control"));
                    }
                    next.renew(&device.id, now);
                    bump = !yours;
                }
                Operation::Control(ControlAction::Release {}) => {
                    if held.is_none() {
                        return Ok(state());
                    }
                    if !yours {
                        return Err(control_required());
                    }
                    next.control = None;
                }
                Operation::Move(body) => next.spot = body.spot,
                Operation::Prepare(body) => {
                    let memo = trimmed(&body.memo)?;
                    if board.was_shared(&next.vm.board) {
                        return Err(shared());
                    }
                    if next.errand.as_ref().is_some_and(|e| {
                        !matches!(e.state, Phase::Draft | Phase::Failed)
                            && !next.envelope.as_ref().is_some_and(|e| e.opened)
                    }) {
                        return Err(errand_active());
                    }
                    let body = format!("{PROMPT}\n\n{memo}");
                    if body.len() > board::MAX_BODY_BYTES {
                        return Err(Error::invalid());
                    }
                    let preview = Preview {
                        digest: hash(&format!("{}\n{body}", next.vm.board)),
                        channel: next.vm.board.clone(),
                        body,
                        vm: next.vm.name.clone(),
                        model: next.vm.model.clone(),
                    };
                    next.errand = Some(Errand {
                        id: fresh_id(),
                        state: Phase::Draft,
                        memo: memo.into(),
                        preview,
                        created_ms: now,
                        confirmed_ms: None,
                        finished_ms: None,
                        error: None,
                        task_id: None,
                    });
                    next.envelope = None;
                }
                Operation::Confirm(body) => {
                    let e = next
                        .errand
                        .as_mut()
                        .filter(|e| e.id == body.id)
                        .ok_or_else(Error::not_found)?;
                    if e.preview.digest != body.digest {
                        return Err(conflict(
                            "digest_mismatch",
                            "The digest does not match the preview",
                        ));
                    }
                    if board.was_shared(&e.preview.channel) {
                        return Err(shared());
                    }
                    e.confirmed_ms = Some(now);
                    e.state = Phase::Waiting;
                    post_task = true;
                }
                Operation::Cancel(body) => {
                    let e = next
                        .errand
                        .as_ref()
                        .filter(|e| e.id == body.id)
                        .ok_or_else(Error::not_found)?;
                    if e.state != Phase::Draft {
                        return Err(errand_active());
                    }
                    next.errand = None;
                }
                Operation::Open(body) => {
                    let e = next
                        .envelope
                        .as_mut()
                        .filter(|e| e.id == body.id)
                        .ok_or_else(Error::not_found)?;
                    e.opened = true;
                    e.opened_ms = Some(now);
                }
                Operation::Conversation(body) => {
                    Uuid::try_parse(&body.id).map_err(|_| Error::invalid())?;
                    let text = trimmed(&body.text)?;
                    if known_turn(current, &body).is_some() {
                        return Err(Error::invalid());
                    }
                    if let CompanionLink::RequestOnly(reason) = link {
                        return Err(Error::new(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "request_only",
                            reason,
                        ));
                    }
                    if next.conversation.last().is_some_and(|t| t.state.active()) {
                        return Err(conflict(
                            "turn_active",
                            "A conversation turn is still active",
                        ));
                    }
                    if next.conversation.len() == TURN_LIMIT {
                        let old = next.conversation.remove(0);
                        let key = Uuid::try_parse(&old.id).map_err(|_| Error::internal())?;
                        next.retired_turns.insert(key.to_string(), hash(&old.text));
                    }
                    next.conversation.push(Turn {
                        id: body.id,
                        device: device.name.clone(),
                        text: text.into(),
                        state: Phase::Waiting,
                        reply: None,
                        error: None,
                        created_ms: now,
                    });
                }
            }
            if bump {
                next.version += 1;
            }
            if next.control.as_ref().is_some_and(|c| c.device == device.id) {
                next.renew(&device.id, now);
            }
            s.replace(saved, next)?;
            if post_task {
                s.link_task(saved, board, id)?;
            }
            let c = &saved.companions[id];
            Ok(c.view(&c.devices[&session.device], now_ms(), &link))
        })
        .await?
    }
}

fn trimmed(text: &str) -> Result<&str, Error> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > MAX_CHARS {
        return Err(Error::invalid());
    }
    Ok(text)
}

fn known_turn(c: &Companion, body: &Conversation) -> Option<bool> {
    let id = Uuid::try_parse(&body.id).ok()?;
    let text = body.text.trim();
    if let Some(turn) = c
        .conversation
        .iter()
        .find(|t| Uuid::try_parse(&t.id) == Ok(id))
    {
        return Some(turn.text == text);
    }
    c.retired_turns
        .get(&id.to_string())
        .map(|digest| *digest == hash(text))
}
