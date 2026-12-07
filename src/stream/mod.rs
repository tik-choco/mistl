//! Stream: screen capture -> H264 -> built-in RTSP server, playable by
//! VRChat video players (AVPro). Two capture backends are selectable via
//! `stream.capture_backend`:
//!
//! - `"native"` (default): in-process capture and encode, no external
//!   tools. `native.rs` grabs BGRA frames off the primary monitor with
//!   Windows Graphics Capture (the `windows-capture` crate), converts them
//!   to NV12 for hardware Media Foundation encoding or I420 for OpenH264
//!   (selected by `stream.encoder`), and hands Annex-B access units directly
//!   to the RTSP server without an MPEG-TS/UDP hop. Windows-only;
//!   `stream.start` returns a
//!   clear error on other platforms.
//! - `"ffmpeg"`: the pre-v0.2 pipeline -- ffmpeg (gdigrab) -> MPEG-TS over
//!   local UDP -> H264 NAL extraction -> RTP packetization -> RTSP server.
//!   Requires `ffmpeg` on `PATH`.
//!
//! Both backends feed the same [`rtsp::RtspServer`], which packetizes into
//! RTP and serves it with a dummy SPS/PPS/NALU keepalive while no real video
//! is flowing yet.
//!
//! Giving `stream.start` an explicit room layers a third thing on top of
//! the same local RTSP serving: it also publishes the capture into that
//! mistlib room, reusing the native backend's pipeline regardless of
//! `stream.capture_backend` (Windows only) -- see `share.rs`'s module doc.
//! Unlike `relay`/`share`, `start` never falls back to the `stream.room`
//! config default for this -- it's the generic entry point, so staying
//! local has to be the outcome whenever nothing was asked for explicitly.

mod capture;
mod ingest;
pub(crate) mod media;
#[cfg(windows)]
mod mf_encoder;
#[cfg(windows)]
mod native;
mod relay;
mod rtp_out;
mod rtsp;
mod selftest;
#[cfg(windows)]
mod share;

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::net::UdpSocket;
use tokio::sync::Mutex;
use tracing::warn;

use crate::config::StreamConfig;
use crate::daemon::AppState;

/// Which capture backend is driving a running [`Pipeline`], selected via
/// `stream.capture_backend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureBackend {
    Native,
    Ffmpeg,
    /// p2p relay of a tc-chat screen share (selected by `stream.relay.start`,
    /// not by `stream.capture_backend`).
    Relay,
    /// Synthetic local test feed (selected by `stream.selftest.start`): a
    /// moving H264 pattern plus an optional tone, for verifying the
    /// RTSP/AVPro serving path (multi-viewer fan-out, the audio track) end to
    /// end without the p2p leg the real relay needs.
    SelfTest,
    /// Publish this machine's own screen capture into a mistlib room
    /// (selected by `stream.share.start`), so any consensus-elected relay in
    /// that room picks it up like a tc-chat share -- see `share.rs`'s module
    /// doc.
    Share,
}

impl CaptureBackend {
    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "native" => Ok(Self::Native),
            "ffmpeg" => Ok(Self::Ffmpeg),
            other => {
                bail!(
                    "invalid stream.capture_backend {other:?}; valid values: \"native\", \"ffmpeg\""
                )
            }
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Ffmpeg => "ffmpeg",
            Self::Relay => "relay",
            Self::SelfTest => "selftest",
            Self::Share => "share",
        }
    }
}

/// The running capture backend: either the ffmpeg child process plus its
/// MPEG-TS ingest task, or the in-process native capture/encode pipeline.
enum Backend {
    Ffmpeg {
        capture: capture::Capture,
        ingest_task: tokio::task::JoinHandle<()>,
    },
    #[cfg(windows)]
    Native(native::NativeCapture),
    Relay(relay::RelayCapture),
    /// The synthetic self-test feed task (see [`selftest::run`]); stopping it
    /// is just aborting that task, which drops its own generator tasks.
    SelfTest(tokio::task::JoinHandle<()>),
    #[cfg(windows)]
    Share(share::ShareCapture),
}

impl Backend {
    /// Stops whichever backend is running. For ffmpeg this aborts the
    /// ingest task and kills the child process; for native this aborts the
    /// forward task and stops the Windows Graphics Capture thread.
    async fn stop(self) {
        match self {
            Backend::Ffmpeg {
                capture,
                ingest_task,
            } => {
                ingest_task.abort();
                capture.stop().await;
            }
            #[cfg(windows)]
            Backend::Native(native) => native.stop().await,
            Backend::Relay(relay) => relay.stop().await,
            Backend::SelfTest(task) => task.abort(),
            #[cfg(windows)]
            Backend::Share(share) => share.stop().await,
        }
    }
}

/// The running pipeline: the capture backend and the RTSP server it feeds.
struct Pipeline {
    backend: Backend,
    backend_kind: CaptureBackend,
    rtsp: Arc<rtsp::RtspServer>,
    rtsp_url: String,
    started_at: Instant,
    /// The room this pipeline's backend joined, if it joined one at all
    /// (`Relay` and `Share`; `Native`/`Ffmpeg`/`SelfTest` have none).
    room: Option<String>,
    window: Option<String>,
}

/// Module-internal state: at most one pipeline runs at a time.
static PIPELINE: OnceLock<Mutex<Option<Pipeline>>> = OnceLock::new();

fn pipeline() -> &'static Mutex<Option<Pipeline>> {
    PIPELINE.get_or_init(|| Mutex::new(None))
}

/// Whether a stream pipeline is running.
pub async fn is_running() -> bool {
    pipeline().lock().await.is_some()
}

/// Handle `stream.*` IPC commands:
/// - `stream.start` `{room?, window?}` -> `{rtsp_url, vrchat_url, room?}` (local screen capture,
///   idempotent: returns the existing URL if already running. Deliberately
///   does *not* fall back to `stream.room` like `relay`/`share` below do --
///   this is the generic entry point, so an explicit `room` is required to
///   opt into publishing; omit it (there is no config-driven way to) and it
///   always stays purely local, using whichever backend
///   `stream.capture_backend` names. Given a room, it also publishes the
///   capture into that mistlib room via the same native-capture pipeline
///   `stream.share.start` below uses, so any consensus-elected relay in
///   that room -- or a direct viewer -- can pick it up. See `share.rs`'s
///   module doc, especially its "Loopback" section)
/// - `stream.relay.start` `{room?}` -> `{rtsp_url, vrchat_url, room}` (tc-chat share relay)
/// - `stream.selftest.start` -> `{rtsp_url, vrchat_url}` (synthetic test feed;
///   the only start allowed while external connections are OFF, and then
///   only on a loopback listener -- see [`ensure_offline_allowed`])
/// - `stream.share.start` `{room?, window?}` -> `{rtsp_url, vrchat_url, room}` (back-compat alias
///   for `stream.start` that, unlike it, falls back to `stream.room` and
///   errors instead of starting local-only when neither is given)
/// - `stream.share.stop` `{}` -> `{stopped: bool}` (identical to `stream.stop`;
///   named separately so a share-specific caller doesn't need to know it
///   shares the single-pipeline slot with every other backend)
/// - `stream.stop` `{}` -> `{stopped: bool}`
/// - `stream.status` `{}` -> `{running, rtsp_url?, vrchat_url?, clients?, backend?}` (the
///   `relay` backend additionally reports `publisher` and `cascade` -- see
///   `relay`'s module doc's "Cascade distribution" section for the latter's
///   shape; a `share` field -- `{active, room?, track_id?, ...}` -- is always
///   present so a caller can check it regardless of what else is running)
pub async fn handle(cmd: &str, args: Value, state: &Arc<AppState>) -> Result<Value> {
    match cmd {
        "stream.start" => {
            let room = args.get("room").and_then(Value::as_str).map(str::to_string);
            let window = parse_window(&args)?;
            match room {
                Some(room) => start(state, CaptureBackend::Share, Some(room), None, window).await,
                None => {
                    let backend = CaptureBackend::parse(&state.config().stream.capture_backend)?;
                    start(state, backend, None, None, window).await
                }
            }
        }
        "stream.relay.start" => {
            let room = args
                .get("room")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| state.config().stream.room.clone());
            let Some(room) = room else {
                bail!(
                    "no relay room: pass --room or set stream.room to the \
                     tc-chat room id of the screen share"
                );
            };
            start(state, CaptureBackend::Relay, Some(room), None, None).await
        }
        "stream.selftest.start" => {
            let opts = parse_selftest_opts(&args)?;
            start(state, CaptureBackend::SelfTest, None, Some(opts), None).await
        }
        "stream.share.start" => {
            let room = args
                .get("room")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| state.config().stream.room.clone());
            let Some(room) = room else {
                bail!("share requires a room: pass --room or set stream.room");
            };
            start(
                state,
                CaptureBackend::Share,
                Some(room),
                None,
                parse_window(&args)?,
            )
            .await
        }
        "stream.share.stop" => stop().await,
        "stream.stop" => stop().await,
        "stream.status" => status().await,
        _ => bail!("`{cmd}` is not implemented yet"),
    }
}

fn parse_window(args: &Value) -> Result<Option<String>> {
    match args.get("window") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(title)) if !title.trim().is_empty() => Ok(Some(title.clone())),
        _ => bail!("window must be a non-empty title substring"),
    }
}

/// Parse the `stream.selftest.start` arguments into [`selftest::SelfTestOpts`].
/// Audio defaults to AAC (the VRChat codec) so the two-track path is exercised
/// by default; `audio: "none"` makes it video-only. Width/height/fps/seconds
/// fall back to the [`selftest::SelfTestOpts::default`] values when absent.
fn parse_selftest_opts(args: &Value) -> Result<selftest::SelfTestOpts> {
    let defaults = selftest::SelfTestOpts::default();
    let audio = match args.get("audio").and_then(Value::as_str) {
        None | Some("aac") => Some(rtp_out::AudioCodec::Aac),
        Some("opus") => Some(rtp_out::AudioCodec::Opus),
        Some("none") => None,
        Some(other) => {
            bail!("invalid selftest audio {other:?}; valid values: \"aac\", \"opus\", \"none\"")
        }
    };
    let as_u32 = |key: &str, fallback: u32| {
        args.get(key)
            .and_then(Value::as_u64)
            .map_or(fallback, |v| v as u32)
    };
    Ok(selftest::SelfTestOpts {
        width: as_u32("width", defaults.width),
        height: as_u32("height", defaults.height),
        frame_rate: as_u32("fps", defaults.frame_rate),
        audio,
        duration: args
            .get("seconds")
            .and_then(Value::as_u64)
            .map(Duration::from_secs),
    })
}

/// Where the RTSP server for `stream.rtsp_url` listens and what it advertises.
/// The listener binds the URL's host only when that host parses as an IP
/// address; any other host (a name, or an IPv6 host, which keeps its
/// brackets) binds 127.0.0.1.
struct RtspTarget {
    host: String,
    port: u16,
    path: String,
    bind_addr: SocketAddr,
}

fn rtsp_target(rtsp_url: &str) -> Result<RtspTarget> {
    let parsed = rtsp_types::Url::parse(rtsp_url).context("invalid stream.rtsp_url")?;
    let host = parsed.host_str().unwrap_or("127.0.0.1").to_string();
    let port = parsed.port().unwrap_or(8554);
    let path = if parsed.path().is_empty() {
        "/stream".to_string()
    } else {
        parsed.path().to_string()
    };
    let bind_ip: IpAddr = host
        .parse()
        .unwrap_or_else(|_| "127.0.0.1".parse().expect("valid IP"));
    Ok(RtspTarget {
        host,
        port,
        path,
        bind_addr: SocketAddr::new(bind_ip, port),
    })
}

/// While external connections are OFF, only the self-test may start, and
/// only on a loopback listener: it joins no room and other machines cannot
/// reach it. Runs before the RTSP server binds. ON leaves every backend as is.
fn ensure_offline_allowed(
    state: &AppState,
    backend_kind: CaptureBackend,
    bind_addr: SocketAddr,
) -> Result<()> {
    if state.network.permitted() {
        return Ok(());
    }
    if state.network.switching() {
        bail!("external connections are switching; wait for the daemon to restart, then try again");
    }
    if backend_kind != CaptureBackend::SelfTest {
        return state.network.require_online();
    }
    if !bind_addr.ip().to_canonical().is_loopback() {
        bail!(
            "external connections are OFF and stream.rtsp_url would listen on {bind_addr}, \
             which other machines can reach; set stream.rtsp_url to a loopback address \
             (for example rtsp://127.0.0.1:8554/stream) or use mistl network on"
        );
    }
    Ok(())
}

/// Ends a self-test whose `seconds` ran out (or whose feed failed): stops its
/// RTSP server and frees the slot, so `stream status` reports it stopped.
/// Runs on the self-test task itself, so the backend handle is dropped
/// (detached) rather than aborted. A newer pipeline is left alone.
async fn retire_selftest(started_at: Instant) {
    let mut guard = pipeline().lock().await;
    if guard.as_ref().is_some_and(|p| p.started_at == started_at) {
        let finished = guard.take().expect("checked above");
        finished.rtsp.stop().await;
        tracing::info!("stream selftest finished; RTSP server stopped");
    }
}

async fn start(
    state: &Arc<AppState>,
    backend_kind: CaptureBackend,
    room: Option<String>,
    selftest_opts: Option<selftest::SelfTestOpts>,
    window: Option<String>,
) -> Result<Value> {
    if window.is_some() && !matches!(backend_kind, CaptureBackend::Native | CaptureBackend::Share) {
        bail!("window capture requires the native capture backend");
    }
    let mut guard = pipeline().lock().await;
    if let Some(existing) = guard.as_ref() {
        if existing.backend_kind != backend_kind {
            bail!(
                "stream already running with backend {:?}; run `stream stop` first",
                existing.backend_kind.as_str()
            );
        }
        if backend_kind == CaptureBackend::Share {
            bail!("already sharing; run `stream stop` (or `stream.share.stop`) first");
        }
        if existing.window != window {
            bail!(
                "stream already running with a different capture target; run `stream stop` first"
            );
        }
        return Ok(json!({
            "rtsp_url": existing.rtsp_url,
            "vrchat_url": vrchat_url(&existing.rtsp_url),
        }));
    }

    let cfg = &state.config().stream;
    // Relayed shares carry audio; the self-test feed carries whatever audio
    // codec its options asked for (so the two-track path is exercised); local
    // capture (including a share, for now -- see share.rs's "Audio" section)
    // stays video-only.
    let audio = match backend_kind {
        CaptureBackend::Relay => Some(rtp_out::AudioCodec::parse(&cfg.audio_codec)?),
        CaptureBackend::SelfTest => selftest_opts.as_ref().and_then(|o| o.audio),
        _ => None,
    };

    let RtspTarget {
        host,
        port,
        path,
        bind_addr,
    } = rtsp_target(&cfg.rtsp_url)?;
    let bind_ip = bind_addr.ip();
    ensure_offline_allowed(state, backend_kind, bind_addr)?;
    // Stamped before the backend starts so the self-test task can retire
    // exactly this pipeline when its `seconds` run out.
    let started_at = Instant::now();

    let rtsp = rtsp::RtspServer::start(bind_addr, cfg.frame_rate, audio)
        .await
        .context("starting RTSP server")?;

    let backend = match backend_kind {
        CaptureBackend::Ffmpeg => start_ffmpeg_backend(cfg, &rtsp).await,
        CaptureBackend::Native => start_native_backend(cfg, &rtsp, window.clone()).await,
        CaptureBackend::Relay => {
            let room = room.clone().expect("relay backend requires a room");
            let codec = audio.expect("relay backend always has an audio codec");
            relay::RelayCapture::spawn(state, room, codec, rtsp.clone())
                .await
                .map(Backend::Relay)
        }
        CaptureBackend::SelfTest => {
            let opts = selftest_opts.expect("selftest backend requires opts");
            let rtsp_for_selftest = rtsp.clone();
            let handle = tokio::spawn(async move {
                if let Err(error) = selftest::run(rtsp_for_selftest, opts).await {
                    warn!(%error, "stream selftest feed ended with error");
                }
                retire_selftest(started_at).await;
            });
            Ok(Backend::SelfTest(handle))
        }
        CaptureBackend::Share => {
            let room = room.clone().expect("share backend requires a room");
            start_share_backend(state, cfg, room, &rtsp, window.clone()).await
        }
    };

    let backend = match backend {
        Ok(backend) => backend,
        Err(error) => {
            rtsp.stop().await;
            return Err(error);
        }
    };

    let advertise_host = if bind_ip.is_unspecified() {
        lan_ip()
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "127.0.0.1".to_string())
    } else {
        host
    };
    let rtsp_url = format!("rtsp://{advertise_host}:{port}{path}");

    let mut response = json!({ "rtsp_url": rtsp_url, "vrchat_url": vrchat_url(&rtsp_url) });
    if let Some(room) = &room {
        response["room"] = json!(room);
    }

    #[cfg(windows)]
    let watch_window = window.is_some();
    *guard = Some(Pipeline {
        backend,
        backend_kind,
        rtsp,
        rtsp_url: rtsp_url.clone(),
        started_at,
        room,
        window,
    });

    #[cfg(windows)]
    if watch_window {
        // Closing the target ends WGC. Retire this exact pipeline, including
        // its RTSP server and any published share, without stopping a newer one.
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let mut guard = pipeline().lock().await;
                let Some(active) = guard.as_ref().filter(|p| p.started_at == started_at) else {
                    break;
                };
                let finished = match &active.backend {
                    Backend::Native(native) => native.is_finished(),
                    Backend::Share(share) => share.is_finished(),
                    _ => false,
                };
                if finished {
                    let active = guard.take().expect("same active pipeline");
                    active.backend.stop().await;
                    active.rtsp.stop().await;
                    tracing::info!("window capture pipeline stopped");
                    break;
                }
            }
        });
    }

    Ok(response)
}

/// Binds the ffmpeg ingest UDP socket *before* spawning ffmpeg, so we own
/// the port ffmpeg is told to send to (no "guess a free port and hope"
/// race), spawns ffmpeg, and starts the MPEG-TS ingest task feeding its
/// output into `rtsp`.
async fn start_ffmpeg_backend(cfg: &StreamConfig, rtsp: &Arc<rtsp::RtspServer>) -> Result<Backend> {
    let ingest_socket = UdpSocket::bind(("127.0.0.1", 0))
        .await
        .context("binding stream ingest UDP socket")?;
    let ingest_port = ingest_socket.local_addr()?.port();

    let capture = capture::Capture::spawn(cfg.frame_rate, ingest_port, cfg.audio_capture).await?;

    let rtsp_for_ingest = rtsp.clone();
    let ingest_task = tokio::spawn(async move {
        if let Err(error) = ingest::run(ingest_socket, rtsp_for_ingest).await {
            warn!(%error, "stream ingest task ended");
        }
    });

    Ok(Backend::Ffmpeg {
        capture,
        ingest_task,
    })
}

#[cfg(windows)]
async fn start_native_backend(
    cfg: &StreamConfig,
    rtsp: &Arc<rtsp::RtspServer>,
    window: Option<String>,
) -> Result<Backend> {
    native::NativeCapture::spawn(
        cfg.frame_rate,
        cfg.max_width,
        cfg.encoder,
        window,
        rtsp.clone(),
        None,
    )
    .await
    .map(Backend::Native)
}

#[cfg(not(windows))]
async fn start_native_backend(
    _cfg: &StreamConfig,
    _rtsp: &Arc<rtsp::RtspServer>,
    _window: Option<String>,
) -> Result<Backend> {
    bail!(
        "stream.capture_backend = \"native\" is only supported on Windows; set \
         stream.capture_backend = \"ffmpeg\" on this platform"
    )
}

#[cfg(windows)]
async fn start_share_backend(
    state: &Arc<AppState>,
    cfg: &StreamConfig,
    room: String,
    rtsp: &Arc<rtsp::RtspServer>,
    window: Option<String>,
) -> Result<Backend> {
    share::ShareCapture::spawn(
        state,
        room,
        cfg.frame_rate,
        cfg.max_width,
        cfg.encoder,
        window,
        rtsp.clone(),
    )
    .await
    .map(Backend::Share)
}

#[cfg(not(windows))]
async fn start_share_backend(
    _state: &Arc<AppState>,
    _cfg: &StreamConfig,
    _room: String,
    _rtsp: &Arc<rtsp::RtspServer>,
    _window: Option<String>,
) -> Result<Backend> {
    bail!("stream share (screen capture) is only supported on Windows")
}

async fn stop() -> Result<Value> {
    let mut guard = pipeline().lock().await;
    match guard.take() {
        Some(pipeline) => {
            pipeline.backend.stop().await;
            pipeline.rtsp.stop().await;
            Ok(json!({ "stopped": true }))
        }
        None => Ok(json!({ "stopped": false })),
    }
}

async fn status() -> Result<Value> {
    let guard = pipeline().lock().await;
    match guard.as_ref() {
        Some(pipeline) => {
            // How long ago real media last moved (`null` = never): the web
            // dashboard compares these against a staleness threshold to
            // animate its topology edges only while data actually flows
            // (dummy RTSP keepalives don't refresh these -- see
            // `RtspServer::flow_ages_ms`).
            let (video_age_ms, audio_age_ms) = pipeline.rtsp.flow_ages_ms().await;
            // Delivery-aware siblings of the above: age since media was last
            // actually dispatched to a *playing* RTSP session, not just
            // received from the browser -- see `RtspServer::delivered_flow_ages_ms`.
            let (video_delivered_age_ms, audio_delivered_age_ms) =
                pipeline.rtsp.delivered_flow_ages_ms().await;
            let mut value = json!({
                "running": true,
                "rtsp_url": pipeline.rtsp_url,
                "vrchat_url": vrchat_url(&pipeline.rtsp_url),
                "clients": pipeline.rtsp.client_count().await,
                "uptime_secs": pipeline.started_at.elapsed().as_secs(),
                "backend": pipeline.backend_kind.as_str(),
                "flow": {
                    "video_age_ms": video_age_ms,
                    "audio_age_ms": audio_age_ms,
                    "video_delivered_age_ms": video_delivered_age_ms,
                    "audio_delivered_age_ms": audio_delivered_age_ms,
                },
            });
            if let Some(room) = &pipeline.room {
                value["room"] = json!(room);
                if let Backend::Relay(relay) = &pipeline.backend {
                    let publisher = relay.publisher();
                    value["publisher_link"] =
                        json!(publisher.as_deref().and_then(media::peer_link));
                    value["publisher"] = json!(publisher);
                    value["cascade"] = relay.cascade_status();
                    value["iq1_packets_dropped"] = json!(relay.iq1_packets_dropped());
                    // Audio-pipeline observability (attached/rtp_packets/
                    // rtp_bytes/frames_sent/transcode_errors) -- see
                    // `RelayCapture::audio_status`'s doc for how to read
                    // these when diagnosing "no sound in VRChat".
                    value["audio"] = relay.audio_status();
                }
            }
            if let Some(window) = &pipeline.window {
                value["window"] = json!(window);
            }
            // `share` is always present (active: false when this pipeline
            // isn't a share) so a caller can check it without first checking
            // `backend`.
            #[cfg(windows)]
            {
                match &pipeline.backend {
                    Backend::Native(native) => value["encoder"] = json!(native.encoder_name()),
                    Backend::Share(share) => value["encoder"] = json!(share.encoder_name()),
                    _ => {}
                }
                value["share"] = match &pipeline.backend {
                    Backend::Share(share) => share.status(),
                    _ => json!({ "active": false }),
                };
            }
            #[cfg(not(windows))]
            {
                value["share"] = json!({ "active": false });
            }
            Ok(value)
        }
        None => Ok(json!({ "running": false, "share": { "active": false } })),
    }
}

/// AVPro's TCP-interleaved URL for an advertised RTSP stream.
pub(crate) fn vrchat_url(rtsp_url: &str) -> String {
    if let Some(address) = rtsp_url.strip_prefix("rtsp://") {
        format!("rtspt://{address}")
    } else {
        rtsp_url.to_owned()
    }
}

/// Best-effort LAN IP discovery (used when `stream.rtsp_url` is configured
/// with a `0.0.0.0` host, so the URL handed back to the caller is one a
/// VRChat client on the LAN can actually reach). Doesn't require any
/// network access: connecting a UDP socket only consults the routing table.
fn lan_ip() -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    socket.local_addr().ok().map(|addr| addr.ip())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_is_an_explicit_nonempty_command_argument() {
        assert_eq!(parse_window(&json!({})).unwrap(), None);
        assert_eq!(parse_window(&json!({"window": null})).unwrap(), None);
        assert_eq!(
            parse_window(&json!({"window": "Stream Lab"})).unwrap(),
            Some("Stream Lab".into())
        );
        assert!(parse_window(&json!({"window": "  "})).is_err());
        assert!(parse_window(&json!({"window": 42})).is_err());
    }

    #[test]
    fn vrchat_url_changes_only_the_scheme() {
        assert_eq!(
            vrchat_url("rtsp://[::1]:8555/custom%20stream?next=rtsp://host"),
            "rtspt://[::1]:8555/custom%20stream?next=rtsp://host"
        );
        assert_eq!(
            vrchat_url("rtsp://127.0.0.1:8554/stream"),
            "rtspt://127.0.0.1:8554/stream"
        );
    }

    #[test]
    fn rtsp_target_binds_ip_literals_and_loopback_otherwise() {
        let bind = |url: &str| rtsp_target(url).unwrap().bind_addr;
        for url in ["rtsp://0.0.0.0:8555/x", "rtsp://192.0.2.10:8555/x"] {
            assert!(!bind(url).ip().is_loopback(), "{url}");
            assert_eq!(bind(url).port(), 8555);
        }
        for url in [
            "rtsp://127.0.0.1:8555/x",
            "rtsp://localhost:8555/x",
            "rtsp://[::1]:8555/x",
            "rtsp://example.test:8555/x",
        ] {
            assert!(bind(url).ip().is_loopback(), "{url}");
        }
        let target = rtsp_target("rtsp://127.0.0.1").unwrap();
        assert_eq!(target.port, 8554);
        assert_eq!(target.path, "/stream");
        assert!(rtsp_target("not a url").is_err());
    }

    #[test]
    fn rejects_unknown_backend_name() {
        let message = CaptureBackend::parse("obs").unwrap_err().to_string();
        assert!(message.contains("obs"), "{message}");
        assert!(message.contains("native"), "{message}");
        assert!(message.contains("ffmpeg"), "{message}");
    }

    #[test]
    fn as_str_roundtrips_through_parse() {
        assert_eq!(
            CaptureBackend::parse("native").unwrap(),
            CaptureBackend::Native
        );
        assert_eq!(
            CaptureBackend::parse("ffmpeg").unwrap(),
            CaptureBackend::Ffmpeg
        );
        for backend in [CaptureBackend::Native, CaptureBackend::Ffmpeg] {
            assert_eq!(CaptureBackend::parse(backend.as_str()).unwrap(), backend);
        }
    }
}
