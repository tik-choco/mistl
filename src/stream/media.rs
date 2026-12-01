//! Room-scoped relay inputs and feedback for local publications.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use mistlib::webrtc::Error;
use mistlib::webrtc::rtp_transceiver::rtp_codec::{RTCRtpCodecCapability, RTPCodecType};
use mistlib::{MediaFeedbackEvent, MediaPacketEvent, MediaTrackEnded, MediaTrackEvent};
use mistlib_core::types::NodeId;
use rtp::packet::Packet;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const MAX_TRACKS: usize = 32;
const MAX_TRACKS_PER_PEER: usize = 4;
const PACKETS_PER_TRACK: usize = 128;
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct RemoteTrack {
    pub room: String,
    pub remote_id: NodeId,
    pub id: String,
    pub kind: RTPCodecType,
    pub codec: RTCRtpCodecCapability,
    source: Source,
}

enum Source {
    WebRtc(MediaTrackEvent),
    Iq1 {
        packets: Arc<tokio::sync::Mutex<mpsc::Receiver<Packet>>>,
        publication: mpsc::WeakSender<Packet>,
    },
}

impl RemoteTrack {
    pub fn webrtc(room: &str, event: MediaTrackEvent) -> Arc<Self> {
        Arc::new(Self {
            room: room.to_owned(),
            remote_id: event.remote_id.clone(),
            id: event.track.id(),
            kind: event.track.kind(),
            codec: event.track.codec().capability,
            source: Source::WebRtc(event),
        })
    }

    pub fn ended(&self) -> bool {
        matches!(&self.source, Source::Iq1 { publication, .. } if publication.upgrade().is_none())
    }

    pub fn reader(&self, capacity: usize) -> RtpReader {
        match &self.source {
            Source::Iq1 { packets, .. } => RtpReader::Iq1(packets.clone()),
            Source::WebRtc(event) => {
                // TWCC timestamps on read. Keep the WebRTC pump independent
                // of decode/forwarding while its bounded queue has room.
                let track = event.track.clone();
                let (tx, packets) = mpsc::channel(capacity);
                let pump = tokio::spawn(async move {
                    loop {
                        let packet = track.read_rtp().await.map(|(p, _)| p);
                        let ended = packet.is_err();
                        if tx.send(packet).await.is_err() || ended {
                            break;
                        }
                    }
                });
                RtpReader::WebRtc { packets, pump }
            }
        }
    }
}

pub(super) enum RtpReader {
    WebRtc {
        packets: mpsc::Receiver<Result<Packet, Error>>,
        pump: JoinHandle<()>,
    },
    Iq1(Arc<tokio::sync::Mutex<mpsc::Receiver<Packet>>>),
}

impl RtpReader {
    pub async fn recv(&mut self) -> Option<Result<Packet, Error>> {
        match self {
            Self::WebRtc { packets, .. } => packets.recv().await,
            Self::Iq1(packets) => {
                let mut rx = packets.lock().await;
                if rx.is_closed() {
                    return None;
                }
                rx.recv().await.map(Ok)
            }
        }
    }
}

impl Drop for RtpReader {
    fn drop(&mut self) {
        if let Self::WebRtc { pump, .. } = self {
            pump.abort();
        }
    }
}

struct Publication {
    kind: RTPCodecType,
    tx: mpsc::Sender<Packet>,
    last_seen: Instant,
}

/// The relay holds the only persistent strong reference. Stopping it also
/// closes every iq1 publication, including tracks cached for a role change.
pub(super) struct RelayInput {
    room: String,
    rtc: mpsc::Sender<MediaTrackEvent>,
    tracks: mpsc::Sender<Arc<RemoteTrack>>,
    /// Keyed by (remote, track id, publication): mistlib numbers each iq1
    /// publication, so a republish of the same track id is a new entry.
    publications: HashMap<(NodeId, String, u32), Publication>,
    pub dropped: u64,
}

static INPUT: Mutex<Weak<Mutex<RelayInput>>> = Mutex::new(Weak::new());

impl RelayInput {
    pub fn subscribe(
        room: &str,
        rtc: mpsc::Sender<MediaTrackEvent>,
        tracks: mpsc::Sender<Arc<RemoteTrack>>,
    ) -> Arc<Mutex<Self>> {
        let relay = Arc::new(Mutex::new(Self {
            room: room.to_owned(),
            rtc,
            tracks,
            publications: HashMap::new(),
            dropped: 0,
        }));
        *INPUT.lock().unwrap() = Arc::downgrade(&relay);
        relay
    }

    fn packet(&mut self, event: MediaPacketEvent, now: Instant) {
        if event.room_id != self.room {
            return;
        }
        let kind = match (event.kind.as_str(), event.clock_rate) {
            ("video", 90_000) if event.mime_type.eq_ignore_ascii_case("video/H264") => {
                RTPCodecType::Video
            }
            ("audio", 48_000) if event.mime_type.eq_ignore_ascii_case("audio/opus") => {
                RTPCodecType::Audio
            }
            _ => {
                tracing::debug!(codec = %event.mime_type, rate = event.clock_rate, "relay: ignoring unsupported iq1 track");
                return;
            }
        };
        let key = (event.remote_id, event.track_id, event.publication);
        // A peer has at most one live publication per track id, so a different
        // number supersedes the old one even when its end notice was lost
        // (mistlib's end queue is lossy) or the link reconnected (numbers
        // restart per link).
        self.publications
            .retain(|(peer, id, number), _| !(*peer == key.0 && *id == key.1 && *number != key.2));
        let publication = if let Some(existing) = self.publications.get_mut(&key) {
            if existing.kind != kind {
                tracing::debug!(track = %key.1, "relay: ignoring conflicting iq1 track kind");
                return;
            }
            existing
        } else {
            if self.publications.len() >= MAX_TRACKS
                || self
                    .publications
                    .keys()
                    .filter(|(peer, _, _)| *peer == key.0)
                    .count()
                    >= MAX_TRACKS_PER_PEER
            {
                self.dropped += 1;
                return;
            }
            let (tx, rx) = mpsc::channel(PACKETS_PER_TRACK);
            let track = Arc::new(RemoteTrack {
                room: event.room_id,
                remote_id: key.0.clone(),
                id: key.1.clone(),
                kind,
                codec: RTCRtpCodecCapability {
                    mime_type: event.mime_type,
                    clock_rate: event.clock_rate,
                    channels: event.channels,
                    ..Default::default()
                },
                source: Source::Iq1 {
                    packets: Arc::new(tokio::sync::Mutex::new(rx)),
                    publication: tx.downgrade(),
                },
            });
            if self.tracks.try_send(track).is_err() {
                self.dropped += 1;
                return;
            }
            self.publications.entry(key).or_insert(Publication {
                tx,
                kind,
                last_seen: now,
            })
        };
        publication.last_seen = now;
        if publication.tx.try_send(event.packet).is_err() {
            self.dropped += 1;
        }
    }

    fn end(&mut self, event: MediaTrackEnded) {
        if event.room_id == self.room {
            self.publications
                .remove(&(event.remote_id, event.track_id, event.publication));
        }
    }

    fn expire(&mut self, now: Instant) {
        self.publications
            .retain(|_, p| now.duration_since(p.last_seen) < IDLE_TIMEOUT);
    }
}

fn with_input(f: impl FnOnce(&mut RelayInput)) {
    let relay = INPUT.lock().unwrap().upgrade();
    if let Some(relay) = relay {
        f(&mut relay.lock().unwrap());
    }
}

pub(crate) fn receive_webrtc(track: MediaTrackEvent) {
    with_input(|relay| {
        let _ = relay.rtc.try_send(track);
    });
}

pub(crate) async fn receive_iq1(
    mut packets: mpsc::UnboundedReceiver<MediaPacketEvent>,
    mut ends: mpsc::Receiver<MediaTrackEnded>,
) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            Some(event) = packets.recv() => with_input(|r| r.packet(event, Instant::now())),
            Some(end) = ends.recv() => {
                // mistlib exposes independent channels. Consume packets already
                // waiting when an end is observed before retiring its queue.
                for _ in 0..packets.len() {
                    if let Some(event) = packets.recv().await {
                        with_input(|r| r.packet(event, Instant::now()));
                    }
                }
                with_input(|r| r.end(end));
            }
            _ = tick.tick() => {
                with_input(|r| r.expire(Instant::now()));
                if packets.is_closed() && packets.is_empty() && ends.is_closed() && ends.is_empty() {
                    break;
                }
            }
        }
    }
}

/// mistlib's cached stats aggregate connections by node across joined rooms.
pub(super) fn peer_link(peer: &str) -> Option<String> {
    let stats: serde_json::Value = serde_json::from_str(&mistlib::app::get_stats()).ok()?;
    let node = stats["nodes"]
        .as_array()?
        .iter()
        .find(|node| node["id"].as_str() == Some(peer))?;
    node["link"].as_str().map(str::to_owned)
}

struct FeedbackRoute {
    room: String,
    track: String,
    tx: mpsc::Sender<()>,
}

static FEEDBACK: Mutex<Vec<FeedbackRoute>> = Mutex::new(Vec::new());

/// One outstanding request per local publication, shared by all its viewers.
pub(super) fn keyframe_requests(room: &str, track: &str) -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel(1);
    let mut routes = FEEDBACK.lock().unwrap();
    routes.retain(|r| !r.tx.is_closed() && (r.room != room || r.track != track));
    routes.push(FeedbackRoute {
        room: room.into(),
        track: track.into(),
        tx,
    });
    rx
}

pub(crate) fn receive_feedback(event: MediaFeedbackEvent) {
    let MediaFeedbackEvent::KeyframeRequest {
        room_id, track_id, ..
    } = event;
    for route in FEEDBACK.lock().unwrap().iter() {
        if route.room == room_id && route.track == track_id {
            let _ = route.tx.try_send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relay() -> (RelayInput, mpsc::Receiver<Arc<RemoteTrack>>) {
        let (tracks, rx) = mpsc::channel(MAX_TRACKS);
        let (rtc, _) = mpsc::channel(1);
        (
            RelayInput {
                room: "room".into(),
                rtc,
                tracks,
                publications: HashMap::new(),
                dropped: 0,
            },
            rx,
        )
    }

    fn packet(peer: &str, track: &str, seq: u16) -> MediaPacketEvent {
        let mut packet = Packet::default();
        packet.header.ssrc = 42;
        packet.header.payload_type = 96;
        packet.header.sequence_number = seq;
        MediaPacketEvent {
            room_id: "room".into(),
            remote_id: NodeId(peer.into()),
            track_id: track.into(),
            stream_id: "screen".into(),
            kind: "video".into(),
            mime_type: "video/H264".into(),
            clock_rate: 90_000,
            channels: 0,
            publication: 0,
            packet,
        }
    }

    fn end(room: &str, peer: &str, track: &str) -> MediaTrackEnded {
        MediaTrackEnded {
            room_id: room.into(),
            remote_id: NodeId(peer.into()),
            track_id: track.into(),
            publication: 0,
        }
    }

    #[tokio::test]
    async fn same_rtp_headers_are_demuxed_by_room_peer_and_track() {
        let (mut input, mut tracks) = relay();
        let now = Instant::now();
        let mut elsewhere = packet("A", "screen", 0);
        elsewhere.room_id = "elsewhere".into();
        input.packet(elsewhere, now);
        for (peer, id, seq) in [
            ("A", "screen", 1),
            ("A", "new", 2),
            ("B", "screen", 3),
            ("A", "screen", 4),
        ] {
            input.packet(packet(peer, id, seq), now);
        }
        let first = tracks.try_recv().unwrap();
        let replacement = tracks.try_recv().unwrap();
        let other = tracks.try_recv().unwrap();
        assert!(tracks.try_recv().is_err());
        let mut reader = first.reader(1);
        for seq in [1, 4] {
            assert_eq!(
                reader.recv().await.unwrap().unwrap().header.sequence_number,
                seq
            );
        }
        assert_eq!(
            replacement
                .reader(1)
                .recv()
                .await
                .unwrap()
                .unwrap()
                .header
                .sequence_number,
            2
        );
        assert_eq!(
            other
                .reader(1)
                .recv()
                .await
                .unwrap()
                .unwrap()
                .header
                .sequence_number,
            3
        );
        input.end(end("elsewhere", "A", "screen"));
        assert!(!first.ended());
        input.end(end("room", "A", "screen"));
        assert!(first.ended());
        assert!(reader.recv().await.is_none());
        assert!(!replacement.ended());
        assert!(!other.ended());
        input.packet(packet("A", "screen", 5), now);
        let restart = tracks.try_recv().unwrap();
        assert!(!Arc::ptr_eq(&first, &restart));
        assert_eq!(
            restart
                .reader(1)
                .recv()
                .await
                .unwrap()
                .unwrap()
                .header
                .sequence_number,
            5
        );
    }

    #[tokio::test]
    async fn queue_drops_new_packets_and_timeout_releases_a_silent_track() {
        let (mut input, mut tracks) = relay();
        let start = Instant::now();
        for seq in 0..PACKETS_PER_TRACK + 2 {
            input.packet(packet("A", "screen", seq as u16), start);
        }
        assert_eq!(input.dropped, 2);
        let track = tracks.try_recv().unwrap();
        let mut reader = track.reader(1);
        for seq in 0..PACKETS_PER_TRACK {
            assert_eq!(
                reader.recv().await.unwrap().unwrap().header.sequence_number as usize,
                seq
            );
        }
        let later = start + Duration::from_secs(1);
        input.packet(packet("A", "screen", 333), later);
        input.expire(start + IDLE_TIMEOUT);
        assert!(!track.ended());
        input.expire(later + IDLE_TIMEOUT);
        assert!(track.ended());
        assert!(reader.recv().await.is_none());
        assert!(input.publications.is_empty());
    }

    #[test]
    fn admission_is_bounded_per_peer_and_per_relay() {
        let (mut input, mut tracks) = relay();
        let now = Instant::now();
        for i in 0..=MAX_TRACKS_PER_PEER {
            input.packet(packet("A", &i.to_string(), 1), now);
        }
        assert_eq!(input.publications.len(), MAX_TRACKS_PER_PEER);
        assert_eq!(input.dropped, 1);
        for i in MAX_TRACKS_PER_PEER..=MAX_TRACKS {
            input.packet(packet(&i.to_string(), "screen", 1), now);
        }
        assert_eq!(input.publications.len(), MAX_TRACKS);
        assert_eq!(input.dropped, 2);
        input.end(end("room", "A", "0"));
        // The control queue is still full even though a publication slot is free.
        input.packet(packet("B", "new", 0), now);
        assert_eq!(input.publications.len(), MAX_TRACKS - 1);
        assert_eq!(input.dropped, 3);
        assert!(tracks.try_recv().unwrap().ended());
        input.packet(packet("B", "new", 1), now);
        assert_eq!(input.publications.len(), MAX_TRACKS);
        assert_eq!(input.dropped, 3);
    }

    #[test]
    fn only_matching_h264_and_opus_descriptors_create_tracks() {
        let (mut input, mut tracks) = relay();
        let now = Instant::now();
        for (kind, mime, rate) in [
            ("video", "video/VP8", 90_000),
            ("video", "video/H264", 48_000),
            ("audio", "video/H264", 90_000),
            ("audio", "audio/opus", 8_000),
        ] {
            let mut p = packet("A", "id", 0);
            p.kind = kind.into();
            p.mime_type = mime.into();
            p.clock_rate = rate;
            input.packet(p, now);
        }
        assert!(tracks.try_recv().is_err());
        let mut opus = packet("A", "id", 0);
        opus.kind = "audio".into();
        opus.mime_type = "audio/OPUS".into();
        opus.clock_rate = 48_000;
        opus.channels = 2;
        input.packet(opus, now);
        let track = tracks.try_recv().unwrap();
        assert_eq!(track.kind, RTPCodecType::Audio);
        assert_eq!(track.codec.channels, 2);
    }

    #[test]
    fn cascade_feedback_only_reaches_the_current_video_subscription() {
        let room = "test-cascade-feedback";
        let mut previous = keyframe_requests(room, "video");
        let mut current = keyframe_requests(room, "video");
        let request = |room: &str, track: &str| {
            receive_feedback(MediaFeedbackEvent::KeyframeRequest {
                room_id: room.into(),
                remote_id: NodeId("viewer".into()),
                track_id: track.into(),
                publication: None,
            })
        };
        request("another-room", "video");
        request(room, "audio");
        assert!(current.try_recv().is_err());
        request(room, "video");
        request(room, "video");
        assert!(previous.try_recv().is_err());
        assert!(current.try_recv().is_ok());
        assert!(current.try_recv().is_err());
    }
}
