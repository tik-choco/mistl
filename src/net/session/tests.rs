use std::collections::VecDeque;

use super::links::*;
use super::*;
use crate::identity::for_test;

const ROOM: &str = "test-room";
const FINISH: u8 = 3;
const ACCEPT: u8 = 4;

struct Node {
    links: Links,
    id: String,
    did: String,
}

impl Node {
    fn new() -> Self {
        let identity = for_test();
        Self {
            id: identity.node_id(),
            did: identity.did().to_owned(),
            links: Links::new(Arc::new(identity)),
        }
    }
    fn key(&self, peer: &str, purpose: Purpose) -> LinkKey {
        LinkKey {
            room: ROOM.into(),
            peer: peer.into(),
            purpose,
        }
    }
    fn init(&mut self, peer: &str, purpose: Purpose, now: Instant) -> Vec<u8> {
        let key = self.key(peer, purpose);
        self.links.initiate(&key, now).unwrap().unwrap()
    }
    fn seal(&mut self, peer: &str, purpose: Purpose, data: &[u8], now: Instant) -> Vec<Vec<u8>> {
        let key = self.key(peer, purpose);
        match self.links.seal(&key, data, now).unwrap() {
            Outbound::Frames(frames) => frames,
            Outbound::NoSession => panic!("no session"),
        }
    }
    fn has(&self, peer: &str, purpose: Purpose, now: Instant) -> bool {
        self.links.has_session(&self.key(peer, purpose), now)
    }
}

type Message = (Purpose, AuthenticatedPeer, Vec<u8>);

/// Delivers `frames` from `a` to `b` and every answer, honestly attributed.
fn exchange(a: &mut Node, b: &mut Node, frames: Vec<Vec<u8>>, now: Instant) -> Vec<Message> {
    let mut queue: VecDeque<_> = frames.into_iter().map(|f| (true, f)).collect();
    let mut messages = Vec::new();
    while let Some((to_b, frame)) = queue.pop_front() {
        let (from, to) = if to_b {
            (&a.id, &mut *b)
        } else {
            (&b.id, &mut *a)
        };
        let received = to.links.receive(ROOM, from, &frame, now);
        queue.extend(received.replies.into_iter().map(|f| (!to_b, f)));
        messages.extend(received.message);
    }
    messages
}

fn connect(a: &mut Node, b: &mut Node, purpose: Purpose, now: Instant) {
    let init = a.init(&b.id, purpose, now);
    assert!(exchange(a, b, vec![init], now).is_empty());
    assert!(a.has(&b.id, purpose, now) && b.has(&a.id, purpose, now));
}

fn connected() -> (Node, Node, Instant) {
    let (mut a, mut b, now) = (Node::new(), Node::new(), Instant::now());
    connect(&mut a, &mut b, Purpose::Tunnel, now);
    (a, b, now)
}

fn is_silent(received: Received) -> bool {
    received.replies.is_empty() && received.message.is_none() && !received.changed
}

/// The frames of one handshake up to, but not including, `kind`.
fn handshake_until(a: &mut Node, b: &mut Node, kind: u8, now: Instant) -> Vec<u8> {
    let mut frame = a.init(&b.id, Purpose::Tunnel, now);
    let mut to_b = true;
    while frame[4] != kind {
        let (from, to) = if to_b {
            (&a.id, &mut *b)
        } else {
            (&b.id, &mut *a)
        };
        frame = to.links.receive(ROOM, from, &frame, now).replies.remove(0);
        to_b = !to_b;
    }
    frame
}

#[test]
fn messages_arrive_with_the_did_of_the_other_side() {
    let (mut a, mut b, now) = connected();
    for (data, forward) in [(&b"ping"[..], true), (b"", true), (b"pong", false)] {
        let (from, to) = if forward {
            (&mut a, &mut b)
        } else {
            (&mut b, &mut a)
        };
        let frames = from.seal(&to.id, Purpose::Tunnel, data, now);
        let got = exchange(from, to, frames, now);
        assert_eq!(got.len(), 1);
        let (purpose, peer, received) = &got[0];
        assert_eq!((*purpose, &received[..]), (Purpose::Tunnel, data));
        assert_eq!((peer.did(), peer.node()), (&from.did[..], &from.id[..]));
        assert_eq!(peer.room(), ROOM);
    }
}

#[test]
fn large_messages_are_split_and_joined_in_any_order() {
    let (mut a, mut b, now) = connected();
    let data: Vec<u8> = (0..200_000u32).map(|n| (n % 251) as u8).collect();
    let mut frames = a.seal(&b.id, Purpose::Tunnel, &data, now);
    assert!(frames.len() > 1);
    frames.reverse();
    let got = exchange(&mut a, &mut b, frames, now);
    assert_eq!(got.len(), 1);
    assert!(got[0].2 == data);
    let key = a.key(&b.id, Purpose::Tunnel);
    assert!(a.links.seal(&key, &vec![0; MAX_MESSAGE + 1], now).is_err());
}

#[test]
fn repeated_messages_are_dropped() {
    let (mut a, mut b, now) = connected();
    let frame = a.seal(&b.id, Purpose::Tunnel, b"once", now).remove(0);
    assert!(b.links.receive(ROOM, &a.id, &frame, now).message.is_some());
    assert!(is_silent(b.links.receive(ROOM, &a.id, &frame, now)));
}

#[test]
fn repeated_handshake_frames_change_nothing() {
    let (mut a, mut b, now) = (Node::new(), Node::new(), Instant::now());
    let init = a.init(&b.id, Purpose::Tunnel, now);
    let response = b.links.receive(ROOM, &a.id, &init, now).replies.remove(0);
    assert!(is_silent(b.links.receive(ROOM, &a.id, &init, now)));
    let finish = a
        .links
        .receive(ROOM, &b.id, &response, now)
        .replies
        .remove(0);
    assert!(is_silent(a.links.receive(ROOM, &b.id, &response, now)));
    let accept = b.links.receive(ROOM, &a.id, &finish, now).replies.remove(0);
    assert!(is_silent(b.links.receive(ROOM, &a.id, &finish, now)));
    assert!(a.links.receive(ROOM, &b.id, &accept, now).changed);
    assert!(is_silent(a.links.receive(ROOM, &b.id, &accept, now)));
    // Nor does the whole recording open a session later.
    assert!(is_silent(b.links.receive(ROOM, &a.id, &init, now)));
    let frames = a.seal(&b.id, Purpose::Tunnel, b"still here", now);
    assert_eq!(exchange(&mut a, &mut b, frames, now).len(), 1);
    // A receiver that restarted answers the old first frame, but only its own
    // new keys fit the rest.
    let mut restarted = Node::new();
    restarted.id = b.id.clone();
    let _ = restarted.links.receive(ROOM, &a.id, &init, now);
    assert!(is_silent(
        restarted.links.receive(ROOM, &a.id, &finish, now)
    ));
    assert!(!restarted.has(&a.id, Purpose::Tunnel, now));
}

#[test]
fn handshakes_do_not_transfer_to_another_room_node_or_purpose() {
    // Relayed to another room, where everybody has the same node id.
    let (mut a, mut b, now) = (Node::new(), Node::new(), Instant::now());
    let init = a.init(&b.id, Purpose::Tunnel, now);
    let response = b
        .links
        .receive("other", &a.id, &init, now)
        .replies
        .remove(0);
    let received = a.links.receive(ROOM, &b.id, &response, now);
    assert!(received.replies.is_empty(), "prologue covers the room");
    assert!(!a.has(&b.id, Purpose::Tunnel, now));

    // Relayed by M to somebody else than the node A addressed.
    let (mut a, mut b, m) = (Node::new(), Node::new(), Node::new());
    let init = a.init(&m.id, Purpose::Tunnel, now);
    for claimed in [&a.id, &m.id] {
        let received = b.links.receive(ROOM, claimed, &init, now);
        let response = received.replies.into_iter().next();
        if let Some(response) = response {
            assert!(is_silent(a.links.receive(ROOM, &m.id, &response, now)));
        }
    }
    assert!(!a.has(&m.id, Purpose::Tunnel, now));

    // Another purpose in the first frame.
    let (mut a, mut b) = (Node::new(), Node::new());
    let mut init = a.init(&b.id, Purpose::Ai, now);
    let at = 4 + 1 + 16;
    init.splice(at..at + 3, [&[6u8][..], b"tunnel"].concat());
    let response = b.links.receive(ROOM, &a.id, &init, now).replies.remove(0);
    assert!(is_silent(a.links.receive(ROOM, &b.id, &response, now)));
    init.splice(at..at + 7, [&[5u8][..], b"other"].concat());
    assert!(is_silent(b.links.receive(ROOM, &a.id, &init, now)));
}

#[test]
fn a_session_serves_one_purpose_only() {
    let (mut a, mut b, now) = connected();
    assert!(!a.has(&b.id, Purpose::Ai, now));
    let key = a.key(&b.id, Purpose::Ai);
    assert!(matches!(
        a.links.seal(&key, b"x", now).unwrap(),
        Outbound::NoSession
    ));
    connect(&mut a, &mut b, Purpose::Ai, now);
    let frames = a.seal(&b.id, Purpose::Ai, b"x", now);
    assert_eq!(exchange(&mut a, &mut b, frames, now)[0].0, Purpose::Ai);
}

#[test]
fn altered_frames_are_refused_and_keep_the_session() {
    for kind in [2, FINISH, ACCEPT] {
        let now = Instant::now();
        let (mut a, mut b) = (Node::new(), Node::new());
        let mut frame = handshake_until(&mut a, &mut b, kind, now);
        *frame.last_mut().unwrap() ^= 1;
        let (from, to) = if kind == FINISH {
            (&a, &mut b)
        } else {
            (&b, &mut a)
        };
        assert!(is_silent(to.links.receive(ROOM, &from.id, &frame, now)));
        assert!(!to.has(&from.id, Purpose::Tunnel, now));
    }

    let (mut a, mut b, now) = connected();
    let good = a.seal(&b.id, Purpose::Tunnel, b"good", now).remove(0);
    for at in [4 + 1 + 16 + 7, good.len() - 1] {
        let mut bad = good.clone();
        bad[at] ^= 1;
        assert!(is_silent(b.links.receive(ROOM, &a.id, &bad, now)));
    }
    for cut in 0..good.len() {
        assert!(
            b.links
                .receive(ROOM, &a.id, &good[..cut], now)
                .message
                .is_none()
        );
    }
    assert!(b.links.receive(ROOM, &a.id, &good, now).message.is_some());
}

#[test]
fn nobody_can_complete_a_handshake_as_another_node() {
    // M runs the protocol correctly with its own key, but states A's id.
    let (a, mut b, mut m, now) = (Node::new(), Node::new(), Node::new(), Instant::now());
    m.links = {
        let identity = for_test();
        m.did = identity.did().to_owned();
        Links::claiming(Arc::new(identity), &a.id)
    };
    let init = m.init(&b.id, Purpose::Tunnel, now);
    let response = b.links.receive(ROOM, &a.id, &init, now).replies.remove(0);
    let finish = m
        .links
        .receive(ROOM, &b.id, &response, now)
        .replies
        .remove(0);
    let received = b.links.receive(ROOM, &a.id, &finish, now);
    assert!(is_silent(received), "the DID must hash to the node id");
    assert!(!b.has(&a.id, Purpose::Tunnel, now));
    assert!(!b.links.is_known(&a.id, Purpose::Tunnel));

    // The same as the responder.
    let init = b.init(&a.id, Purpose::Tunnel, now);
    let response = m.links.receive(ROOM, &b.id, &init, now).replies.remove(0);
    let finish = b
        .links
        .receive(ROOM, &a.id, &response, now)
        .replies
        .remove(0);
    let accept = m.links.receive(ROOM, &b.id, &finish, now).replies.remove(0);
    assert!(is_silent(b.links.receive(ROOM, &a.id, &accept, now)));
    assert!(!b.has(&a.id, Purpose::Tunnel, now));
}

#[test]
fn forged_frames_do_not_end_a_session() {
    let (mut a, mut b, now) = connected();
    let mut m = Node::new();
    // Somebody else's handshake and data, stated to be from A.
    let init = m.init(&b.id, Purpose::Tunnel, now);
    b.links.receive(ROOM, &a.id, &init, now);
    let sid = a.seal(&b.id, Purpose::Tunnel, b"", now).remove(0)[5..21].to_vec();
    for kind in 0..=255u8 {
        if kind == 6 {
            continue;
        }
        let frame = [&MAGIC[..], &[kind], &sid, &[0; 90]].concat();
        assert!(b.links.receive(ROOM, &a.id, &frame, now).message.is_none());
    }
    // A reset at most makes B start a new handshake before it sends.
    let reset = [&MAGIC[..], &[6], &sid].concat();
    b.links.receive(ROOM, &a.id, &reset, now);
    assert!(!b.has(&a.id, Purpose::Tunnel, now));
    let frames = a.seal(&b.id, Purpose::Tunnel, b"still here", now);
    assert_eq!(exchange(&mut a, &mut b, frames, now).len(), 1);
}

#[test]
fn both_sides_starting_at_once_settle_on_one_session() {
    let (mut a, mut b, now) = (Node::new(), Node::new(), Instant::now());
    let (from_a, from_b) = (
        a.init(&b.id, Purpose::Tunnel, now),
        b.init(&a.id, Purpose::Tunnel, now),
    );
    exchange(&mut a, &mut b, vec![from_a.clone()], now);
    exchange(&mut b, &mut a, vec![from_b.clone()], now);
    let sid = |frame: &[u8]| frame[5..21].to_vec();
    let used = sid(&a.seal(&b.id, Purpose::Tunnel, b"x", now)[0]);
    assert_eq!(used, sid(&b.seal(&a.id, Purpose::Tunnel, b"y", now)[0]));
    let smaller = if a.id < b.id { &from_a } else { &from_b };
    assert_eq!(used, sid(smaller));
}

#[test]
fn a_restarted_peer_is_noticed_and_reconnected() {
    let (mut a, mut b, now) = connected();
    // B lost its keys: it answers with a reset, at most once a second.
    b.links.forget_room(ROOM);
    let frames = a.seal(&b.id, Purpose::Tunnel, b"lost", now);
    assert!(exchange(&mut a, &mut b, frames, now).is_empty());
    assert!(!a.has(&b.id, Purpose::Tunnel, now));
    connect(&mut a, &mut b, Purpose::Tunnel, now);

    // A transport reconnect alone also asks for a new handshake, while late
    // messages of the old session still arrive.
    let late = a.seal(&b.id, Purpose::Tunnel, b"late", now);
    b.links.reconnected(ROOM, &a.id);
    assert!(!b.has(&a.id, Purpose::Tunnel, now));
    assert_eq!(exchange(&mut a, &mut b, late, now).len(), 1);
}

#[test]
fn sessions_are_renewed_and_expire() {
    let (mut a, mut b, start) = connected();
    let key = a.key(&b.id, Purpose::Tunnel);
    assert!(!a.links.needs_rekey(&key, start));
    let later = start + Duration::from_secs(31 * 60);
    assert!(a.links.needs_rekey(&key, later));
    let old = a.seal(&b.id, Purpose::Tunnel, b"old", later).remove(0);
    connect(&mut a, &mut b, Purpose::Tunnel, later);
    assert!(!a.links.needs_rekey(&key, later));
    let new = a.seal(&b.id, Purpose::Tunnel, b"new", later).remove(0);
    assert_ne!(old[5..21], new[5..21]);
    // Messages in flight during the change still count, expired ones do not.
    assert!(b.links.receive(ROOM, &a.id, &old, later).message.is_some());
    let expired = start + Duration::from_secs(61 * 60);
    let mut unused = old.clone();
    unused[28] ^= 1;
    assert!(
        b.links
            .receive(ROOM, &a.id, &unused, expired)
            .message
            .is_none()
    );
    assert!(
        b.links
            .receive(ROOM, &a.id, &new, expired)
            .message
            .is_some()
    );
    let much_later = later + Duration::from_secs(61 * 60);
    assert!(!a.has(&b.id, Purpose::Tunnel, much_later));
}

#[test]
fn slow_handshakes_time_out() {
    for kind in [2, FINISH, ACCEPT] {
        let now = Instant::now();
        let (mut a, mut b) = (Node::new(), Node::new());
        let frame = handshake_until(&mut a, &mut b, kind, now);
        let late = now + HANDSHAKE_TIMEOUT;
        let (from, to) = if kind == FINISH {
            (&a, &mut b)
        } else {
            (&b, &mut a)
        };
        assert!(is_silent(to.links.receive(ROOM, &from.id, &frame, late)));
        assert!(!to.has(&from.id, Purpose::Tunnel, late));
    }
}

#[test]
fn floods_are_bounded_and_do_not_displace_sessions() {
    let (mut a, mut b, now) = connected();
    // One claimed sender may start 30 handshakes a minute.
    let mut m = Node::new();
    let answered = (0..100)
        .filter(|_| {
            let init = m.init(&b.id, Purpose::Tunnel, now);
            let key = m.key(&b.id, Purpose::Tunnel);
            m.links.abandon(&key);
            !b.links
                .receive(ROOM, "flooder", &init, now)
                .replies
                .is_empty()
        })
        .count();
    assert_eq!(answered, 30);
    // Many claimed senders run into the limit for all, in state as well.
    let mut answered = 0;
    for i in 0..2000 {
        let init = m.init(&b.id, Purpose::Tunnel, now);
        let key = m.key(&b.id, Purpose::Tunnel);
        m.links.abandon(&key);
        let room = format!("room-{}", i % 8);
        let from = format!("{i:016x}");
        answered += b.links.receive(&room, &from, &init, now).replies.len();
        assert!(b.links.pending_responses() <= 256);
    }
    assert!((1000..1200).contains(&answered), "{answered}");
    let frames = a.seal(&b.id, Purpose::Tunnel, b"still here", now);
    assert_eq!(exchange(&mut a, &mut b, frames, now).len(), 1);
    // And the table recovers.
    let later = now + Duration::from_secs(61);
    let mut c = Node::new();
    connect(&mut c, &mut b, Purpose::Tunnel, later);
}

#[test]
fn a_peer_that_used_sessions_stays_known() {
    let (a, mut b, now) = connected();
    assert!(b.links.is_known(&a.id, Purpose::Tunnel));
    assert!(!b.links.is_known(&a.id, Purpose::Ai));
    b.links.forget_room(ROOM);
    assert!(b.links.is_known(&a.id, Purpose::Tunnel));
    assert!(!b.has(&a.id, Purpose::Tunnel, now));
    assert!(!b.links.remember(&a.id, Purpose::Tunnel));
    assert!(b.links.remember(&a.id, Purpose::Ai));
}

#[test]
fn own_frames_and_foreign_formats_are_ignored() {
    let (mut a, _, now) = connected();
    let id = a.id.clone();
    let mut m = Node::new();
    let init = m.init(&id, Purpose::Tunnel, now);
    assert!(is_silent(a.links.receive(ROOM, &id, &init, now)));
    for data in [&b""[..], b"{}", &MAGIC, &[0, b'm', b's', 2, 1]] {
        assert!(is_silent(a.links.receive(ROOM, &m.id, data, now)));
    }
}

/// Tunnels have no plaintext form, whatever is known about the peer.
#[tokio::test]
async fn a_required_purpose_never_falls_back_to_plaintext() {
    use super::{plaintext_sender, send};
    assert!(plaintext_sender("old-peer", Purpose::Tunnel).is_none());
    for purpose in [Purpose::Ai, Purpose::Escrow, Purpose::Capability] {
        assert!(plaintext_sender("old-peer", purpose).is_some());
    }
    let error = send("room", "old-peer", Purpose::Tunnel, vec![1]).await;
    assert!(error.unwrap_err().to_string().contains("session"));
}

impl Node {
    /// A node that uses `id(did)` as its node id.
    fn stating(id: impl FnOnce(&str) -> String) -> Self {
        let identity = for_test();
        let did = identity.did().to_owned();
        let id = id(&did);
        Self {
            links: Links::claiming(Arc::new(identity), &id),
            id,
            did,
        }
    }
}

#[test]
fn a_key_bound_node_id_is_accepted_on_either_side() {
    use crate::identity::key_bound_node_id_for_did as bound;
    let now = Instant::now();
    for (mut a, mut b) in [
        (Node::stating(bound), Node::new()),
        (Node::new(), Node::stating(bound)),
        (Node::stating(bound), Node::stating(bound)),
    ] {
        connect(&mut a, &mut b, Purpose::Tunnel, now);
        for forward in [true, false] {
            let (from, to) = if forward {
                (&mut a, &mut b)
            } else {
                (&mut b, &mut a)
            };
            let frames = from.seal(&to.id, Purpose::Tunnel, b"hi", now);
            let got = exchange(from, to, frames, now);
            assert_eq!(got.len(), 1);
            let peer = &got[0].1;
            assert_eq!((peer.did(), peer.node()), (&from.did[..], &from.id[..]));
        }
    }
}

#[test]
fn a_node_id_that_only_resembles_the_key_bound_one_is_refused() {
    let count = crate::identity::wrong_node_ids_for_did(for_test().did()).len();
    let now = Instant::now();
    for i in 0..count {
        let wrong = |did: &str| crate::identity::wrong_node_ids_for_did(did).swap_remove(i);
        let (mut m, mut b) = (Node::stating(wrong), Node::new());
        let id = m.id.clone();
        // It opens the session.
        let init = m.init(&b.id, Purpose::Tunnel, now);
        exchange(&mut m, &mut b, vec![init], now);
        assert!(!b.has(&id, Purpose::Tunnel, now), "{id}");
        // It answers one.
        let (mut m, mut b) = (Node::stating(wrong), Node::new());
        let id = m.id.clone();
        let init = b.init(&id, Purpose::Tunnel, now);
        exchange(&mut b, &mut m, vec![init], now);
        assert!(!b.has(&id, Purpose::Tunnel, now), "{id}");
    }
}

#[test]
fn both_node_ids_of_a_peer_share_one_account() {
    let did = for_test().did().to_owned();
    let short = AuthenticatedPeer::for_test(ROOM, &did);
    let bound = AuthenticatedPeer::key_bound_for_test(ROOM, &did);
    assert_ne!(short.node(), bound.node());
    assert_eq!(short.account(), short.node());
    assert_eq!(
        Sender::from(short).account(),
        Sender::from(bound.clone()).account()
    );
    assert_ne!(
        Sender::from(bound.node()).account(),
        Sender::from(bound.clone()).account()
    );
}
