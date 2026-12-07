//! Request recovery for opted-in local agents. Conversation and tool state stay in memory.

use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::tools;
use crate::statefile;

pub type PendingQueue = Arc<Mutex<Pending>>;

const VERSION: u32 = 1;
const TURN_PREVIEW_CHARS: usize = 512;

#[derive(Default)]
pub struct Pending {
    pub steer: Vec<String>,
    pub follow_up: Vec<String>,
    store: Option<Store>,
    park_on_finish: bool,
    warning: Option<String>,
}

struct Store {
    path: PathBuf,
    // Held for the life of the session. A second process must not recover
    // a live turn or replace the first process's snapshot.
    lock: File,
    state: State,
}

#[derive(Serialize, Deserialize)]
struct State {
    version: u32,
    steer: Vec<SavedText>,
    follow_up: Vec<SavedText>,
    recovery: Vec<Recovery>,
    current: Option<Turn>,
    last_done: Option<Turn>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: VERSION,
            steer: Vec::new(),
            follow_up: Vec::new(),
            recovery: Vec::new(),
            current: None,
            last_done: None,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct SavedText {
    text: Option<String>,
    truncated: bool,
}

impl SavedText {
    fn new(text: &str, limit: usize) -> Self {
        // Omit the entire request when the existing tool redactor identifies
        // a token. A modified request must not become a retry candidate.
        let safe = tools::redact_output(text) == text;
        let end = text.char_indices().nth(limit).map(|(i, _)| i);
        Self {
            text: safe.then(|| text[..end.unwrap_or(text.len())].to_owned()),
            truncated: safe && end.is_some(),
        }
    }

    fn display(&self) -> String {
        match &self.text {
            Some(text) => {
                let mut preview: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if let Some((end, _)) = preview.char_indices().nth(100) {
                    preview.truncate(end);
                    preview.push('…');
                }
                if self.truncated {
                    preview.push_str(" [summary only]");
                }
                preview
            }
            None => "[text omitted]".into(),
        }
    }

    fn retry_text(&self) -> Option<&str> {
        if self.truncated {
            return None;
        }
        self.text.as_deref()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", content = "request", rename_all = "snake_case")]
enum Recovery {
    Steer(SavedText),
    FollowUp(SavedText),
    Turn(Turn),
}

impl Recovery {
    fn request(&self) -> &SavedText {
        match self {
            Self::Steer(text) | Self::FollowUp(text) => text,
            Self::Turn(turn) => &turn.request,
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Steer(_) => "steer".into(),
            Self::FollowUp(_) => "follow-up".into(),
            Self::Turn(turn) if turn.status == Status::Queued => "queued turn".into(),
            Self::Turn(turn) => format!(
                "interrupted turn ({})",
                turn.reason.as_deref().unwrap_or("unknown")
            ),
        }
    }

    fn interrupted(&self) -> bool {
        matches!(self, Self::Turn(turn) if turn.status == Status::Interrupted)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Queued,
    Running,
    Done,
    Interrupted,
}

#[derive(Serialize, Deserialize)]
struct Turn {
    request: SavedText,
    status: Status,
    started_at: Option<DateTime<Utc>>,
    ended_at: Option<DateTime<Utc>>,
    reason: Option<String>,
}

impl Turn {
    fn queued(text: &str) -> Self {
        Self {
            request: SavedText::new(text, usize::MAX),
            status: Status::Queued,
            started_at: None,
            ended_at: None,
            reason: None,
        }
    }

    fn finish(&mut self, reason: Option<&str>) {
        self.status = if reason.is_some() {
            Status::Interrupted
        } else {
            Status::Done
        };
        self.ended_at = Some(Utc::now());
        self.reason = reason.map(str::to_owned);
    }
}

impl Store {
    fn open(path: PathBuf) -> Result<(Self, Option<String>)> {
        statefile::create_private_dir(path.parent().context("missing request state directory")?)?;
        let mut options = File::options();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options.open(path.with_extension("lock"))?;
        lock.try_lock()
            .context("workspace request state is already in use or could not be locked")?;
        let (state, warning) = match fs::read(&path) {
            Err(error) if error.kind() == ErrorKind::NotFound => (State::default(), None),
            Err(error) => return Err(error.into()),
            Ok(bytes) => match Self::decode(&bytes) {
                Ok(state) => (state, None),
                Err(error) => {
                    let backup =
                        path.with_extension(format!("invalid-{:016x}.json", rand::random::<u64>()));
                    fs::rename(&path, &backup).with_context(|| {
                        format!("could not move aside invalid request state ({error})")
                    })?;
                    statefile::restrict_existing(&backup);
                    (
                        State::default(),
                        Some(format!(
                            "Saved requests could not be read ({error}). The file was moved aside. Starting with an empty queue."
                        )),
                    )
                }
            },
        };
        Ok((Self { path, lock, state }, warning))
    }

    fn decode(bytes: &[u8]) -> Result<State> {
        // Keep parser errors out of the UI since a damaged file may contain
        // arbitrary request text.
        let invalid = |_| anyhow::anyhow!("invalid request file");
        let document: serde_json::Value = serde_json::from_slice(bytes).map_err(invalid)?;
        let version = document["version"]
            .as_u64()
            .context("missing request file version")?;
        ensure!(
            version == u64::from(VERSION),
            "unknown request file version"
        );
        serde_json::from_value(document).map_err(invalid)
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // Release the lock even if a concurrent fork still has the descriptor
        // open until exec.
        let _ = self.lock.unlock();
    }
}

impl Pending {
    pub(super) fn for_workspace(root: &Path) -> Self {
        let path = crate::config::data_dir().map(|dir| {
            let key = Sha256::digest(root.as_os_str().as_encoded_bytes());
            dir.join("agent").join(format!("{key:x}.json"))
        });
        match path {
            Ok(path) => Self::open(path),
            Err(error) => Self::unavailable(error),
        }
    }

    pub(in crate::agent) fn open(path: PathBuf) -> Self {
        let (mut store, warning) = match Store::open(path) {
            Ok(opened) => opened,
            Err(error) => return Self::unavailable(error),
        };
        let state = &mut store.state;
        let recovered =
            !state.steer.is_empty() || !state.follow_up.is_empty() || state.current.is_some();
        state
            .recovery
            .extend(state.steer.drain(..).map(Recovery::Steer));
        state
            .recovery
            .extend(state.follow_up.drain(..).map(Recovery::FollowUp));
        if let Some(mut turn) = state.current.take() {
            if turn.status == Status::Running {
                turn.finish(Some("restart"));
            }
            state.recovery.push(Recovery::Turn(turn));
        }
        let mut pending = Self {
            store: Some(store),
            warning,
            ..Self::default()
        };
        if recovered {
            pending.save();
        }
        pending
    }

    fn unavailable(error: anyhow::Error) -> Self {
        Self {
            warning: Some(format!(
                "Request recovery unavailable for this session ({error:#})."
            )),
            ..Self::default()
        }
    }

    pub fn take_warning(&mut self) -> Option<String> {
        self.warning.take()
    }

    pub fn recovery_summary(&self) -> Option<String> {
        let items = &self.store.as_ref()?.state.recovery;
        if items.is_empty() {
            return None;
        }
        let interrupted = items.iter().filter(|item| item.interrupted()).count();
        Some(format!(
            "Unprocessed requests: {} / Interrupted turns: {interrupted}. Use /pending to review them.",
            items.len() - interrupted,
        ))
    }

    pub fn recovery_list(&self) -> String {
        let Some(store) = &self.store else {
            return self.warning.clone().unwrap_or_else(|| {
                "Request recovery is unavailable. Use --persist-requests to enable it for a local workspace.".into()
            });
        };
        use std::fmt::Write;

        let mut text = self
            .recovery_summary()
            .unwrap_or_else(|| "No saved requests to review.".into());
        if !store.state.recovery.is_empty() {
            for (i, item) in store.state.recovery.iter().enumerate() {
                let _ = write!(
                    text,
                    "\n{}. {}: {}",
                    i + 1,
                    item.label(),
                    item.request().display()
                );
            }
            text.push_str("\nUse /pending retry <number> to send again or /pending discard <number> to remove.");
        }
        if let Some(turn) = &store.state.last_done
            && let Some(ended) = turn.ended_at
        {
            let _ = write!(
                text,
                "\nLast completed at {}: {}",
                ended.format("%Y-%m-%d %H:%M UTC"),
                turn.request.display()
            );
        }
        text
    }

    pub fn retry(&mut self, index: usize) -> Result<String> {
        let items = self.recovery_items()?;
        let item = items
            .get(index)
            .context("No saved request with that number.")?;
        let text = item.request().retry_text().context("Full request text is unavailable. Enter the request again or discard the saved entry.")?.to_owned();
        items.remove(index);
        self.stage_turn(&text);
        Ok(text)
    }

    pub fn discard(&mut self, index: usize) -> Result<()> {
        let items = self.recovery_items()?;
        ensure!(index < items.len(), "No saved request with that number.");
        items.remove(index);
        self.save();
        Ok(())
    }

    fn recovery_items(&mut self) -> Result<&mut Vec<Recovery>> {
        Ok(&mut self
            .store
            .as_mut()
            .context("Request recovery is unavailable.")?
            .state
            .recovery)
    }

    pub fn push(&mut self, text: String, follow_up: bool) {
        if follow_up {
            self.follow_up.push(text);
        } else {
            self.steer.push(text);
        }
        self.save();
    }

    pub fn pop(&mut self) -> Option<String> {
        let text = self.follow_up.pop().or_else(|| self.steer.pop());
        if text.is_some() {
            self.save();
        }
        text
    }

    pub fn take_steer(&mut self) -> Vec<String> {
        let texts = std::mem::take(&mut self.steer);
        if !texts.is_empty() {
            self.save();
        }
        texts
    }

    pub fn stage_turn(&mut self, text: &str) {
        if let Some(store) = &mut self.store {
            store.state.current = Some(Turn::queued(text));
            self.save();
        }
    }

    pub(super) fn start_turn(&mut self, text: &str) {
        if let Some(store) = &mut self.store {
            let turn = store
                .state
                .current
                .get_or_insert_with(|| Turn::queued(text));
            turn.request = SavedText::new(text, TURN_PREVIEW_CHARS);
            turn.status = Status::Running;
            turn.started_at = Some(Utc::now());
            self.save();
        }
    }

    pub(super) fn finish_turn(&mut self, reason: Option<&str>) {
        if let Some(store) = &mut self.store
            && let Some(mut turn) = store.state.current.take()
        {
            turn.finish(reason);
            self.park_on_finish = reason.is_some();
            if reason.is_some() {
                store.state.recovery.push(Recovery::Turn(turn));
            } else {
                store.state.last_done = Some(turn);
            }
            self.save();
        }
    }

    /// Transfer the live queue into the next turn in one snapshot. A stopped
    /// persistent turn parks leftovers for explicit recovery instead.
    pub fn after_turn(&mut self, cancelled: bool) -> (Vec<String>, Option<String>) {
        let park = std::mem::take(&mut self.park_on_finish) || cancelled;
        if park && let Some(store) = &mut self.store {
            store.state.recovery.extend(
                self.steer
                    .drain(..)
                    .map(|text| Recovery::Steer(SavedText::new(&text, usize::MAX))),
            );
            store.state.recovery.extend(
                self.follow_up
                    .drain(..)
                    .map(|text| Recovery::FollowUp(SavedText::new(&text, usize::MAX))),
            );
            self.save();
            return (Vec::new(), self.recovery_summary());
        }
        let mut texts = std::mem::take(&mut self.steer);
        texts.append(&mut self.follow_up);
        if !cancelled && !texts.is_empty() {
            self.stage_turn(&texts.join("\n\n"));
        }
        (texts, None)
    }

    fn save(&mut self) {
        let Some(store) = &mut self.store else { return };
        store.state.steer = self
            .steer
            .iter()
            .map(|text| SavedText::new(text, usize::MAX))
            .collect();
        store.state.follow_up = self
            .follow_up
            .iter()
            .map(|text| SavedText::new(text, usize::MAX))
            .collect();
        let result = serde_json::to_vec(&store.state)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| statefile::write_private(&store.path, &bytes));
        if let Err(error) = result {
            self.warning = Some(format!(
                "Could not save request state. Recent changes may be missing after restart ({error:#})."
            ));
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::agent) struct Scratch(PathBuf);

    impl Scratch {
        pub(in crate::agent) fn new() -> Self {
            Self(std::env::temp_dir().join(format!("mistl-agent-{}", uuid::Uuid::new_v4())))
        }

        pub(in crate::agent) fn path(&self) -> PathBuf {
            self.0.join("requests.json")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn read(dir: &Scratch) -> State {
        Store::decode(&fs::read(dir.path()).unwrap()).unwrap()
    }

    #[test]
    fn submit_and_consume_pending_requests_and_record_turns() {
        let dir = Scratch::new();
        let mut pending = Pending::open(dir.path());
        pending.stage_turn("first turn");
        assert!(matches!(read(&dir).current.unwrap().status, Status::Queued));
        pending.start_turn("first turn");
        assert!(read(&dir).current.unwrap().started_at.is_some());

        pending.push("steer".into(), false);
        pending.push("follow-up".into(), true);
        assert_eq!(read(&dir).steer[0].retry_text(), Some("steer"));
        assert_eq!(read(&dir).follow_up[0].retry_text(), Some("follow-up"));
        assert_eq!(pending.take_steer(), ["steer"]);
        assert!(read(&dir).steer.is_empty());
        pending.finish_turn(None);

        assert_eq!(pending.after_turn(false).0, ["follow-up"]);
        let state = read(&dir);
        assert!(state.follow_up.is_empty());
        let next = state.current.unwrap();
        assert!(matches!(next.status, Status::Queued));
        assert_eq!(next.request.retry_text(), Some("follow-up"));
        let done = state.last_done.unwrap();
        assert!(matches!(done.status, Status::Done));
        assert!(done.started_at <= done.ended_at);
        assert!(done.ended_at.is_some());
    }

    #[test]
    fn restart_recovers_running_turn_and_ignores_leftover_temp_file() {
        let dir = Scratch::new();
        let path = dir.path();
        let mut pending = Pending::open(path.clone());
        pending.start_turn("in-flight");
        pending.push("queued steer".into(), false);
        pending.push("queued follow-up".into(), true);
        drop(pending);

        let temp = path.with_extension("0000000000000000.tmp");
        fs::write(&temp, b"{ half of a later snapshot").unwrap();
        let mut pending = Pending::open(path.clone());
        assert_eq!(pending.take_warning(), None);
        assert!(pending.steer.is_empty() && pending.follow_up.is_empty());
        assert!(pending.after_turn(false).0.is_empty());
        let state = read(&dir);
        assert!(state.current.is_none());
        assert_eq!(state.recovery.len(), 3);
        assert!(state.recovery[2].interrupted());
        assert!(
            pending
                .recovery_list()
                .contains("interrupted turn (restart): in-flight")
        );
        assert_eq!(fs::read(temp).unwrap(), b"{ half of a later snapshot");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        // A second restart should show the same items once each.
        drop(pending);
        assert_eq!(
            Pending::open(path)
                .store
                .as_ref()
                .unwrap()
                .state
                .recovery
                .len(),
            3
        );
    }

    #[test]
    fn invalid_and_unknown_request_files_are_moved_aside() {
        for bytes in [b"{invalid".as_slice(), br#"{"version":99}"#] {
            let dir = Scratch::new();
            fs::create_dir(&dir.0).unwrap();
            fs::write(dir.path(), bytes).unwrap();
            let mut pending = Pending::open(dir.path());
            assert!(pending.take_warning().unwrap().contains("moved aside"));
            assert!(pending.recovery_summary().is_none());
            assert!(!dir.path().exists());
            let backup = fs::read_dir(&dir.0)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| path.to_string_lossy().contains(".invalid-"))
                .unwrap();
            assert_eq!(fs::read(backup).unwrap(), bytes);
            pending.stage_turn("new request");
            assert_eq!(
                read(&dir).current.unwrap().request.retry_text(),
                Some("new request")
            );
        }
    }

    #[test]
    fn token_text_is_omitted_and_truncated_turns_cannot_be_retried() {
        let dir = Scratch::new();
        let mut pending = Pending::open(dir.path());
        let secret = "Read https://example.test/?token=only-a-test";
        pending.stage_turn(secret);
        pending.push(secret.into(), true);
        assert!(
            !fs::read_to_string(dir.path())
                .unwrap()
                .contains("only-a-test")
        );
        let long = "語".repeat(TURN_PREVIEW_CHARS + 1);
        pending.stage_turn(&long);
        assert_eq!(
            read(&dir).current.unwrap().request.retry_text(),
            Some(long.as_str())
        );
        pending.start_turn(&long);
        pending.finish_turn(Some("cancelled"));
        pending.after_turn(true);
        assert_eq!(
            read(&dir).recovery[0]
                .request()
                .text
                .as_ref()
                .unwrap()
                .chars()
                .count(),
            TURN_PREVIEW_CHARS
        );
        assert!(pending.retry(0).is_err());
        assert!(pending.retry(1).is_err());
    }

    #[test]
    fn another_session_cannot_recover_a_live_turn() {
        let dir = Scratch::new();
        let mut owner = Pending::open(dir.path());
        owner.start_turn("still running");
        let mut concurrent = Pending::open(dir.path());
        assert!(
            concurrent
                .take_warning()
                .unwrap()
                .contains("already in use")
        );
        concurrent.push("memory only".into(), false);
        assert!(read(&dir).steer.is_empty());
        assert!(matches!(
            read(&dir).current.unwrap().status,
            Status::Running
        ));
    }
}
