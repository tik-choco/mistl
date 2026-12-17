//! Brings rooms back that the pinned mistlib (0.8.0-beta.7) leaves alone. Without
//! this, both cases last until the daemon is restarted:
//!
//! 1. **The first attempt to join failed** because no signaling relay or relay
//!    list was reachable. mistlib reports `EVENT_ROOM_JOIN_FAILED` and forgets the
//!    room. It is asked for again here.
//! 2. **The last peer of a joined room was lost.** mistlib does not reconnect an
//!    ICE+QUIC link that timed out, and the two sides no longer react to each
//!    other's announcements: they were answered before, under the same signaling
//!    key. A new session has a new key, so the room is left and joined again.
//!    Rooms that still have a peer are not touched.
//!
//! Features keep their hold on the room all the while. A later mistlib may do
//! either by itself; this is then redundant, not wrong.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use mistlib_core::signaling::reconnect::ReconnectBackoff;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::Instant;
use tracing::{info, warn};

use super::{JOIN_STATES, JoinState, ROOMS, RoomUse};
use crate::daemon::AppState;

/// Delay before the first new session of a room that lost its last peer. It
/// doubles up to [`LOST_MAX_DELAY`], +/-20%.
const LOST_FIRST_DELAY: Duration = Duration::from_secs(3);
const LOST_MAX_DELAY: Duration = Duration::from_secs(300);
/// New sessions after one loss, over about 20 minutes. The peer may be gone for
/// good, and one that returns later announces itself with a new key.
const LOST_ATTEMPTS: u32 = 10;
/// Bound for closing the old session.
const LEAVE_TIMEOUT: Duration = Duration::from_secs(5);

enum Event {
    Joined(String),
    JoinFailed(String),
    PeerConnected { room: String, peer: String },
    PeerLost { room: String, peer: String },
}

static EVENTS: OnceLock<UnboundedSender<Event>> = OnceLock::new();
static STOPPED: AtomicBool = AtomicBool::new(false);

/// Starts the supervisor. Called once, before the first room is joined.
pub(super) fn start(state: &Arc<AppState>) {
    let (tx, rx) = unbounded_channel();
    if EVENTS.set(tx).is_ok() {
        tokio::spawn(run(state.clone(), rx));
    }
}

/// No more joins: the daemon is stopping and leaves every room.
pub(super) fn stop() {
    STOPPED.store(true, Ordering::SeqCst);
}

/// Takes note of a room event. Called on mistlib's dispatch thread.
pub(super) fn observe(event_type: u32, room: &str, peer: &str) {
    let (room, peer) = (room.to_string(), peer.to_string());
    let event = match event_type {
        mistlib::EVENT_ROOM_JOINED => Event::Joined(room),
        mistlib::EVENT_ROOM_JOIN_FAILED => Event::JoinFailed(room),
        mistlib::EVENT_PEER_CONNECTED => Event::PeerConnected { room, peer },
        mistlib::EVENT_PEER_DISCONNECTED => Event::PeerLost { room, peer },
        _ => return,
    };
    if let Some(tx) = EVENTS.get() {
        let _ = tx.send(event);
    }
}

/// When to do something about which room.
#[derive(Default)]
struct Schedule {
    failed: BTreeMap<String, Failed>,
    /// Who is connected, as far as the events tell.
    peers: BTreeMap<String, BTreeSet<String>>,
    lost: BTreeMap<String, Lost>,
}

/// Retried after 0.5 s, doubling up to 30 s, +/-20%, until the room is joined.
#[derive(Default)]
struct Failed {
    backoff: ReconnectBackoff,
    /// `None` while an attempt is under way.
    due: Option<Instant>,
}

struct Lost {
    peer: String,
    attempts: u32,
    due: Instant,
}

#[derive(Debug, PartialEq)]
enum Action {
    Join {
        room: String,
    },
    /// `peers` were connected before.
    Renew {
        room: String,
        peers: BTreeSet<String>,
    },
}

impl Schedule {
    fn record(&mut self, event: Event, now: Instant) {
        match event {
            Event::JoinFailed(room) => {
                let retry = self.failed.entry(room).or_default();
                retry.due = Some(now + retry.backoff.next_delay());
            }
            Event::Joined(room) => {
                self.failed.remove(&room);
                // All rooms use the same relays, so the others need not wait.
                for retry in self.failed.values_mut() {
                    retry.due = retry.due.map(|due| due.min(now));
                }
            }
            Event::PeerConnected { room, peer } => {
                self.lost.remove(&room);
                self.peers.entry(room).or_default().insert(peer);
            }
            Event::PeerLost { room, peer } => {
                // Also reported for a peer that could never be reached. A new
                // session does not help there, and two such nodes would keep
                // making each other start one.
                if !self.peers.get_mut(&room).is_some_and(|p| p.remove(&peer)) {
                    return;
                }
                let lost = Lost {
                    peer,
                    attempts: 0,
                    due: now + lost_delay(0),
                };
                self.lost.insert(room, lost);
            }
        }
    }

    fn next(&self) -> Option<Instant> {
        let failed = self.failed.values().filter_map(|retry| retry.due);
        failed.chain(self.lost.values().map(|lost| lost.due)).min()
    }

    /// What is due, each planned again in case it does not help.
    fn take_due(&mut self, now: Instant) -> Vec<Action> {
        let mut actions = Vec::new();
        for (room, retry) in &mut self.failed {
            if retry.due.is_some_and(|due| due <= now) {
                retry.due = None;
                actions.push(Action::Join { room: room.clone() });
            }
        }
        for (room, lost) in &mut self.lost {
            if lost.due <= now {
                lost.attempts += 1;
                lost.due = now + lost_delay(lost.attempts);
                // A room that is not joined is left to the retries above.
                if !self.failed.contains_key(room) {
                    let mut peers = self.peers.get(room).cloned().unwrap_or_default();
                    peers.insert(lost.peer.clone());
                    actions.push(Action::Renew {
                        room: room.clone(),
                        peers,
                    });
                }
            }
        }
        self.lost.retain(|_, lost| lost.attempts < LOST_ATTEMPTS);
        actions
    }
}

fn lost_delay(attempts: u32) -> Duration {
    let delay = LOST_FIRST_DELAY.saturating_mul(1 << attempts.min(16));
    // Both sides notice a broken link; they should not keep renewing at once.
    delay
        .min(LOST_MAX_DELAY)
        .mul_f64(0.8 + 0.4 * rand::random::<f64>())
}

async fn run(state: Arc<AppState>, mut events: UnboundedReceiver<Event>) {
    let mut schedule = Schedule::default();
    loop {
        let next = schedule.next();
        tokio::select! {
            event = events.recv() => match event {
                Some(event) => schedule.record(event, Instant::now()),
                None => return,
            },
            () = tokio::time::sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => {}
        }
        for action in schedule.take_due(Instant::now()) {
            // Turning external connections off takes effect before the restart.
            if STOPPED.load(Ordering::SeqCst) || state.network.require_online().is_err() {
                return;
            }
            match action {
                Action::Join { room } => {
                    if !join_again(&room).await {
                        schedule.failed.remove(&room);
                    }
                }
                Action::Renew { room, peers } => {
                    if !renew(&state, &room, &peers).await {
                        schedule.lost.remove(&room);
                    }
                }
            }
        }
    }
}

fn join_state(room: &str) -> Option<JoinState> {
    let states = JOIN_STATES.read().expect("net join states poisoned");
    states.get(room).cloned()
}

/// Asks mistlib for `room` again. Returns whether the room still needs it.
async fn join_again(room: &str) -> bool {
    // Held over the join, so that a leave cannot overtake it.
    let rooms = ROOMS.lock().await;
    if !rooms.contains_key(room) || !matches!(join_state(room), Some(JoinState::Waiting(_))) {
        return false;
    }
    info!(room, "net: joining again after a failure");
    join(room).await;
    true
}

/// Gives `room` a new session, unless it has a peer. Returns whether the room
/// still needs it.
async fn renew(state: &AppState, room: &str, peers: &BTreeSet<String>) -> bool {
    let rooms = ROOMS.lock().await;
    let Some(holds) = rooms.get(room) else {
        return false;
    };
    // Published media tracks belong to the session and would be lost with it.
    if holds.counts.contains_key(&RoomUse::Stream) {
        return false;
    }
    if join_state(room) != Some(JoinState::Joined) {
        return true;
    }
    let connected = super::room_connections().await;
    if connected
        .iter()
        .any(|(joined, peers)| joined == room && !peers.is_empty())
    {
        return false;
    }
    for peer in peers {
        // mistlib is still at it.
        if ["connecting", "reconnecting"]
            .contains(&super::peer_connection_state(peer).await.as_str())
        {
            return true;
        }
    }
    info!(room, "net: the last peer was lost; starting a new session");
    if let Some(state) = JOIN_STATES
        .write()
        .expect("net join states poisoned")
        .get_mut(room)
    {
        *state = JoinState::Connecting;
    }
    leave(room).await;
    if !STOPPED.load(Ordering::SeqCst) && state.network.require_online().is_ok() {
        join(room).await;
    }
    true
}

async fn join(room: &str) {
    let to_join = room.to_string();
    if let Err(error) = tokio::task::spawn_blocking(move || mistlib::app::join_room(to_join)).await
    {
        warn!(%error, room, "net: joining again failed");
    }
}

/// Returns once the session is closed: off the tokio runtime, mistlib runs the
/// teardown to completion (see [`super::shutdown`]).
async fn leave(room: &str) {
    let to_leave = room.to_string();
    let (done, closed) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("mistl-net-leave".into())
        .spawn(move || {
            mistlib::app::leave_room_id(to_leave);
            let _ = done.send(());
        });
    if let Err(error) = spawned {
        warn!(%error, room, "net: could not close the old session");
    } else if tokio::time::timeout(LEAVE_TIMEOUT, closed).await.is_err() {
        warn!(room, "net: closing the old session timed out");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(room: &str) -> Event {
        Event::JoinFailed(room.into())
    }

    fn lost(room: &str) -> Event {
        Event::PeerLost {
            room: room.into(),
            peer: "peer".into(),
        }
    }

    fn connected(room: &str) -> Event {
        Event::PeerConnected {
            room: room.into(),
            peer: "peer".into(),
        }
    }

    fn join(room: &str) -> Action {
        Action::Join { room: room.into() }
    }

    fn renew(room: &str) -> Action {
        Action::Renew {
            room: room.into(),
            peers: ["peer".to_string()].into(),
        }
    }

    fn assert_delay(delay: Duration, seconds: f64) {
        let delay = delay.as_secs_f64();
        assert!(
            (seconds * 0.79..=seconds * 1.21).contains(&delay),
            "{delay} is not about {seconds}"
        );
    }

    #[test]
    fn a_failed_room_is_retried_until_it_is_joined_with_growing_delays() {
        let mut schedule = Schedule::default();
        let mut now = Instant::now();
        assert_eq!(schedule.next(), None);
        for seconds in [0.5, 1.0, 2.0, 4.0, 8.0, 16.0, 30.0, 30.0, 30.0] {
            schedule.record(failed("a"), now);
            let due = schedule.next().expect("a retry is planned");
            assert_delay(due - now, seconds);
            assert_eq!(schedule.take_due(now), []);
            now = due;
            assert_eq!(schedule.take_due(now), [join("a")]);
            // Not again before the attempt reports.
            assert_eq!(schedule.next(), None);
        }
        schedule.record(Event::Joined("a".into()), now);
        assert!(schedule.failed.is_empty());
    }

    #[test]
    fn a_joined_room_brings_the_retries_of_the_others_forward() {
        let mut schedule = Schedule::default();
        let now = Instant::now();
        for _ in 0..7 {
            schedule.record(failed("a"), now);
            schedule.record(failed("b"), now);
        }
        assert!(schedule.next().unwrap() > now + Duration::from_secs(20));
        schedule.record(Event::Joined("a".into()), now);
        assert_eq!(schedule.take_due(now), [join("b")]);
        // An attempt under way is not doubled.
        schedule.record(Event::Joined("c".into()), now);
        assert_eq!(schedule.take_due(now), []);
    }

    #[test]
    fn a_room_without_its_last_peer_is_renewed_until_one_connects_or_it_is_hopeless() {
        let mut schedule = Schedule::default();
        let mut now = Instant::now();
        schedule.record(connected("a"), now);
        schedule.record(lost("a"), now);
        for seconds in [3.0, 6.0, 12.0] {
            let due = schedule.next().unwrap();
            assert_delay(due - now, seconds);
            now = due;
            assert_eq!(schedule.take_due(now), [renew("a")]);
        }
        schedule.record(connected("a"), now);
        assert_eq!(schedule.next(), None);

        schedule.record(lost("a"), now);
        let began = now;
        let mut attempts = 0;
        while let Some(due) = schedule.next() {
            now = due;
            attempts += schedule.take_due(now).len();
            // A handshake that came to nothing does not start this over.
            schedule.record(lost("a"), now);
        }
        assert_eq!(attempts, LOST_ATTEMPTS as usize);
        assert!((now - began) < Duration::from_secs(30 * 60));
    }

    #[test]
    fn a_room_that_is_not_joined_is_retried_but_not_renewed() {
        let mut schedule = Schedule::default();
        let now = Instant::now();
        schedule.record(connected("a"), now);
        schedule.record(lost("a"), now);
        schedule.record(failed("a"), now);
        let later = now + Duration::from_secs(5);
        assert_eq!(schedule.take_due(later), [join("a")]);
        schedule.record(Event::Joined("a".into()), later);
        // Its peer is still missing.
        let due = schedule.next().unwrap();
        assert_eq!(schedule.take_due(due), [renew("a")]);
    }

    #[test]
    fn a_peer_that_never_connected_does_not_renew_the_room() {
        let mut schedule = Schedule::default();
        schedule.record(lost("a"), Instant::now());
        assert_eq!(schedule.next(), None);
    }

    #[tokio::test]
    async fn a_room_nobody_holds_is_dropped() {
        assert!(!super::join_again("rejoin-test-left").await);
    }
}
