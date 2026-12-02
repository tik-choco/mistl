//! Native (ffmpeg-free) capture backend: Windows Graphics Capture (via the
//! `windows-capture` crate) grabs BGRA frames off a monitor or window,
//! converts them to NV12 or I420 and encodes them with Media Foundation
//! or OpenH264, then hands the resulting Annex-B access units directly to
//! the RTSP server -- the same
//! hand-off [`super::ingest`] uses for the `ffmpeg` backend, just without a
//! MPEG-TS/UDP hop in between. Mirrors mistlink's Go pipeline (GDI capture +
//! OpenH264 via `pion/mediadevices`), adapted to in-process capture here.
//!
//! Windows-only: [`NativeCapture::spawn`] is the only entry point other
//! modules call, and `stream::mod` only compiles this module `#[cfg(windows)]`.

#![cfg(windows)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use anyhow::Result;
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, EncodedBitStream, Encoder, EncoderConfig, FrameRate, IntraFramePeriod,
    RateControlMode, UsageType,
};
use openh264::formats::YUVSlices;
use tokio::sync::mpsc;
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

use super::mf_encoder::{MfEncoder, MfOutput};
use super::rtsp::RtspServer;
use crate::config::StreamEncoder;

const NAL_TYPE_SPS: u8 = 7;
const NAL_TYPE_PPS: u8 = 8;

/// Target encoder bitrate: ~4 Mbps, matching a reasonable 1080p30 real-time
/// screen-share budget.
pub(super) const TARGET_BITRATE_BPS: u32 = 4_000_000;

// One AU in flight and one waiting at each asynchronous hand-off.
pub(super) const AU_QUEUE_CAPACITY: usize = 1;
const STATS_INTERVAL: Duration = Duration::from_secs(5);
// The one-slot forward channel can still contain the previous AU for a
// scheduler tick after send(). Give the receiver a brief chance to dequeue
// it before dropping the next raw frame, without growing the queue.
const FORWARD_RESERVE_GRACE: Duration = Duration::from_millis(5);

#[derive(Default)]
struct StageStats {
    count: u64,
    total: Duration,
    max: Duration,
}

impl StageStats {
    fn record(&mut self, elapsed: Duration) {
        self.count += 1;
        self.total += elapsed;
        self.max = self.max.max(elapsed);
    }

    fn avg_ms(&self) -> f64 {
        self.total.as_secs_f64() * 1000.0 / self.count.max(1) as f64
    }

    fn max_ms(&self) -> f64 {
        self.max.as_secs_f64() * 1000.0
    }
}

/// Shared, fixed-size counters; never hold the lock while mapping or encoding.
struct CaptureStats {
    encoder: String,
    since: Instant,
    arrived: u64,
    encoded: u64,
    paced_or_invalid: u64,
    replaced: u64,
    encoder_skipped: u64,
    forward_full: u64,
    share_dropped: u64,
    map: StageStats,
    convert: StageStats,
    encode: StageStats,
}

impl CaptureStats {
    fn new(now: Instant) -> Self {
        Self {
            encoder: String::new(),
            since: now,
            arrived: 0,
            encoded: 0,
            paced_or_invalid: 0,
            replaced: 0,
            encoder_skipped: 0,
            forward_full: 0,
            share_dropped: 0,
            map: StageStats::default(),
            convert: StageStats::default(),
            encode: StageStats::default(),
        }
    }

    fn report_if_due(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.since);
        if elapsed < STATS_INTERVAL {
            return;
        }
        tracing::info!(
            encoder = %self.encoder,
            interval_secs = elapsed.as_secs_f64(),
            frames_arrived = self.arrived,
            frames_encoded = self.encoded,
            frames_dropped =
                self.paced_or_invalid + self.replaced + self.encoder_skipped + self.forward_full,
            paced_or_invalid = self.paced_or_invalid,
            mailbox_replaced = self.replaced,
            encoder_skipped = self.encoder_skipped,
            forward_full = self.forward_full,
            share_dropped = self.share_dropped,
            achieved_fps = self.encoded as f64 / elapsed.as_secs_f64(),
            map_avg_ms = self.map.avg_ms(),
            map_count = self.map.count,
            map_max_ms = self.map.max_ms(),
            convert_avg_ms = self.convert.avg_ms(),
            convert_count = self.convert.count,
            convert_max_ms = self.convert.max_ms(),
            encode_avg_ms = self.encode.avg_ms(),
            encode_count = self.encode.count,
            encode_max_ms = self.encode.max_ms(),
            "native capture summary"
        );
        let encoder = std::mem::take(&mut self.encoder);
        *self = Self::new(now);
        self.encoder = encoder;
    }
}

type SharedStats = Arc<Mutex<CaptureStats>>;

/// Error type for the capture handler. `windows-capture` recommends
/// `Box<dyn Error + Send + Sync>` for this exact use case (see its own
/// example in `lib.rs`), which lets every underlying error (`openh264`,
/// `windows-capture`, `windows`) convert in via `?`.
type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A running native capture pipeline: the Windows Graphics Capture session
/// (on its own OS thread, owned by `windows-capture`), its encoder worker,
/// and the tokio task that forwards encoded access units into the RTSP server.
pub struct NativeCapture {
    control: Option<CaptureControl<Capturer, BoxError>>,
    stats: SharedStats,
    forward_task: tokio::task::JoinHandle<()>,
}

impl NativeCapture {
    /// Starts capturing the primary monitor or a uniquely matching window
    /// at `frame_rate` fps (extra
    /// frames beyond that are dropped), downscaling to `max_width` when
    /// wider, encoding H.264, and forwarding access units to `rtsp`.
    ///
    /// `share` is an optional second consumer of every encoded access unit
    /// (Annex-B bytes, same shape `rtsp` gets): `stream::share::ShareCapture`
    /// passes one so it can RTP-packetize and publish the exact same capture
    /// into a mistlib room alongside the local RTSP feed, without a second
    /// capture/encode pipeline.
    pub(super) async fn spawn(
        frame_rate: u32,
        max_width: u32,
        encoder: StreamEncoder,
        window: Option<String>,
        rtsp: Arc<RtspServer>,
        share: Option<(mpsc::Sender<CapturedAu>, mpsc::Receiver<()>)>,
    ) -> Result<Self> {
        let (share, requests) = share.unzip();
        let (tx, rx) = mpsc::channel::<EncodedAu>(AU_QUEUE_CAPACITY);
        let stats = Arc::new(Mutex::new(CaptureStats::new(Instant::now())));
        let resync = Arc::new(AtomicBool::new(false));
        let forward_task =
            tokio::spawn(forward_loop(rx, rtsp, share, stats.clone(), resync.clone()));

        let flags = NativeFlags {
            frame_rate: frame_rate.max(1),
            max_width,
            encoder,
            dimensions: (0, 0),
            requests,
            tx,
            stats: stats.clone(),
            resync,
        };

        // Setting up WinRT/D3D11/the capture session involves blocking COM
        // and device-creation calls, and `start_free_threaded` itself blocks
        // briefly waiting for the new thread to report back -- none of that
        // belongs on a tokio worker thread.
        let control = tokio::task::spawn_blocking(move || start_capture(flags, window))
            .await
            .context("native capture setup task panicked")??;

        Ok(Self {
            control: Some(control),
            stats,
            forward_task,
        })
    }

    pub(super) fn encoder_name(&self) -> String {
        self.stats.lock().unwrap().encoder.clone()
    }

    pub(super) fn is_finished(&self) -> bool {
        self.control
            .as_ref()
            .is_none_or(CaptureControl::is_finished)
    }

    /// Stops capture and forwarding, waiting for the capture and encoder
    /// threads to exit. `CaptureControl::stop` posts a `WM_QUIT` to the
    /// capture thread's message loop and joins it; dropping its handler
    /// then closes the encoder mailbox and joins the encoder too.
    pub async fn stop(mut self) {
        self.forward_task.abort();
        if let Some(control) = self.control.take() {
            let _ = tokio::task::spawn_blocking(move || control.stop()).await;
        }
    }
}

impl Drop for NativeCapture {
    fn drop(&mut self) {
        self.forward_task.abort();
        if let Some(control) = self.control.take() {
            // Best-effort: `CaptureControl::stop` blocks joining the capture
            // thread, which Drop can't `.await`. Explicit `stop()` (used by
            // `stream.stop`) already does this properly; this is only a
            // backstop for a `NativeCapture` dropped without it.
            std::thread::spawn(move || {
                let _ = control.stop();
            });
        }
    }
}

fn find_window(title: &str) -> Result<Window> {
    anyhow::ensure!(!title.trim().is_empty(), "window title must not be empty");
    let mut matches = Window::enumerate()
        .context("enumerating capturable windows")?
        .into_iter()
        .filter(|window| window.title().is_ok_and(|name| name.contains(title)));
    let window = matches
        .next()
        .with_context(|| format!("no capturable window has a title containing {title:?}"))?;
    anyhow::ensure!(
        matches.next().is_none(),
        "multiple capturable windows have titles containing {title:?}; use a more specific title"
    );
    Ok(window)
}

/// Keep the COM MTA alive for the lifetime of the process. windows-core
/// caches agile WinRT activation factories in process-wide statics, while
/// windows-capture releases its MTA usage cookie at the end of each session.
/// If the last MTA user exits, a subsequent capture can call an invalid
/// cached factory. In particular, stopping the hardware encoder can release
/// the last MTA reference before a software-only capture starts.
///
/// Intentionally retain one usage reference (not one per capture); the OS
/// releases it on process exit. Individual WGC and MF workers still balance
/// their own apartment initialization and shutdown.
fn ensure_capture_mta() -> Result<()> {
    static MTA: OnceLock<Result<(), windows::core::Error>> = OnceLock::new();
    MTA.get_or_init(|| unsafe { CoIncrementMTAUsage().map(|_| ()) })
        .clone()
        .context("keeping the capture COM MTA alive")
}

fn start_capture(
    mut flags: NativeFlags,
    window: Option<String>,
) -> Result<CaptureControl<Capturer, BoxError>> {
    ensure_capture_mta()?;
    if let Some(title) = window {
        let window = find_window(&title)?;
        if flags.encoder != StreamEncoder::Software {
            let w = u32::try_from(window.width()?).context("invalid window width")?;
            let h = u32::try_from(window.height()?).context("invalid window height")?;
            flags.dimensions = scaled_dimensions(w, h, flags.max_width);
        }
        let settings = Settings::new(
            window,
            CursorCaptureSettings::WithoutCursor,
            DrawBorderSettings::WithoutBorder,
            SecondaryWindowSettings::Exclude,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            flags,
        );
        return Capturer::start_free_threaded(settings).context("starting window capture");
    }
    let monitor = Monitor::primary().context("finding the primary monitor to capture")?;

    if flags.encoder != StreamEncoder::Software {
        if let (Ok(w), Ok(h)) = (monitor.width(), monitor.height()) {
            flags.dimensions = scaled_dimensions(w, h, flags.max_width);
        }
    }

    let settings = Settings::new(
        monitor,
        CursorCaptureSettings::Default,
        DrawBorderSettings::WithoutBorder,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        flags,
    );

    Capturer::start_free_threaded(settings).context("starting Windows Graphics Capture")
}

/// Flags passed through [`Settings`] into [`Capturer::new`].
struct NativeFlags {
    requests: Option<mpsc::Receiver<()>>,
    frame_rate: u32,
    max_width: u32,
    encoder: StreamEncoder,
    dimensions: (u32, u32),
    tx: mpsc::Sender<EncodedAu>,
    stats: SharedStats,
    resync: Arc<AtomicBool>,
}

/// One encoded access unit with its original capture time.
#[derive(Clone)]
pub(super) struct CapturedAu {
    pub(super) annex_b: bytes::Bytes,
    pub(super) capture_time: Duration,
    pub(super) is_idr: bool,
}

/// One or more slices (plus optional SPS/PPS), all start-code prefixed,
/// and the SPS/PPS caches to hand to the
/// RTSP server -- mirroring [`super::ingest::process_nal`]'s behavior for
/// the ffmpeg backend.
pub(super) struct EncodedAu {
    pub(super) frame: CapturedAu,
    pub(super) sps: Option<Vec<u8>>,
    pub(super) pps: Option<Vec<u8>>,
}

/// Each output has its own origin (the first AU actually seen by that output).
/// Keep an extended counter until the final cast so duplicates, backwards
/// capture times and the normal 32-bit RTP wrap all work the same way.
#[derive(Default)]
pub(super) struct CaptureRtpClock {
    first: Option<Duration>,
    last_ticks: Option<u128>,
}

impl CaptureRtpClock {
    pub(super) fn timestamp(&mut self, capture_time: Duration) -> u32 {
        let first = *self.first.get_or_insert(capture_time);
        let elapsed = capture_time.saturating_sub(first);
        let ticks = elapsed.as_nanos() * u128::from(super::rtp_out::CLOCK_RATE) / 1_000_000_000;
        let ticks = self.last_ticks.map_or(ticks, |last| {
            let ticks = ticks.max(last + 1);
            // Even a gap of an entire RTP clock cycle must not reuse the
            // previous on-wire timestamp.
            ticks + u128::from(ticks as u32 == last as u32)
        });
        self.last_ticks = Some(ticks);
        ticks as u32
    }
}

/// Receives encoded access units from the encoder thread and forwards
/// them to the RTSP server (and, if `share` is set, to the share publisher
/// too -- sharing the same reference-counted Annex-B bytes), doing the `.await`-requiring work the
/// capture callback (a plain synchronous fn on a non-tokio thread) can't do
/// itself.
async fn forward_loop(
    mut rx: mpsc::Receiver<EncodedAu>,
    rtsp: Arc<RtspServer>,
    share: Option<mpsc::Sender<CapturedAu>>,
    stats: SharedStats,
    resync: Arc<AtomicBool>,
) {
    let mut clock = CaptureRtpClock::default();
    let mut share_resyncing = false;
    while let Some(unit) = rx.recv().await {
        if let Some(share_tx) = &share {
            if forward_share_frame(share_tx, &unit.frame, &mut share_resyncing, &resync) {
                stats.lock().unwrap().share_dropped += 1;
            }
        }
        if let Some(sps) = unit.sps {
            rtsp.update_sps(sps).await;
        }
        if let Some(pps) = unit.pps {
            rtsp.update_pps(pps).await;
        }
        let ts = clock.timestamp(unit.frame.capture_time);
        rtsp.send_video_access_unit_at(&unit.frame.annex_b, ts)
            .await;
    }
}

/// Returns true for a dropped share frame. Never resume a broken H.264
/// prediction chain with a P frame; loss here must not stall local RTSP.
fn forward_share_frame(
    tx: &mpsc::Sender<CapturedAu>,
    frame: &CapturedAu,
    resyncing: &mut bool,
    resync: &AtomicBool,
) -> bool {
    if tx.is_closed() {
        return false;
    }
    if *resyncing && !frame.is_idr {
        resync.store(true, Ordering::Relaxed);
        return true;
    }
    match tx.try_send(frame.clone()) {
        Ok(()) => {
            if *resyncing {
                resync.store(false, Ordering::Relaxed);
            }
            *resyncing = false;
            false
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
            *resyncing = true;
            resync.store(true, Ordering::Relaxed);
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// The capture callback only maps and converts; encoding happens independently.
struct Capturer {
    worker: EncoderWorker,
    converter: BgraConverter,
    stats: SharedStats,
    max_width: u32,
    frame_interval: Duration,
    next_frame_at: Option<Instant>,
    capture_clock: CaptureClock,
}

/// Use WGC's SystemRelativeTime (100 ns ticks) when available. Anchor the
/// arrival-time fallback to the same elapsed-time domain.
#[derive(Default)]
struct CaptureClock {
    first_arrival: Option<Instant>,
    source_origin: Option<(i64, Duration)>,
    last_source: Option<(Instant, Duration)>,
}

impl CaptureClock {
    fn time(&mut self, arrival: Instant, source_ticks: Option<i64>) -> Duration {
        let first = *self.first_arrival.get_or_insert(arrival);
        let elapsed = arrival.saturating_duration_since(first);
        if let Some(ticks) = source_ticks {
            let (origin, offset) = *self.source_origin.get_or_insert((ticks, elapsed));
            let delta = ticks.saturating_sub(origin);
            if delta >= 0 {
                let time = offset + Duration::from_nanos((delta as u64).saturating_mul(100));
                self.last_source = Some((arrival, time));
                return time;
            }
        }
        self.last_source.map_or(elapsed, |(at, time)| {
            time + arrival.saturating_duration_since(at)
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameFormat {
    I420,
    Nv12,
}

struct RawFrame {
    format: FrameFormat,
    yuv: Vec<u8>,
    width: usize,
    height: usize,
    capture_time: Duration,
}

struct MailboxState {
    pending: Option<RawFrame>,
    free: Vec<Vec<u8>>,
    closed: bool,
}

/// At most three YUV buffers: callback, encoder and one pending latest frame.
/// The callback never holds this lock while copying/colour converting, and
/// the worker never holds it while encoding.
struct LatestFrame {
    nv12: AtomicBool,
    state: Mutex<MailboxState>,
    ready: Condvar,
}

impl LatestFrame {
    fn new() -> Self {
        Self {
            nv12: AtomicBool::new(false),
            state: Mutex::new(MailboxState {
                pending: None,
                free: vec![Vec::new(), Vec::new(), Vec::new()],
                closed: false,
            }),
            ready: Condvar::new(),
        }
    }

    fn format(&self) -> FrameFormat {
        if self.nv12.load(Ordering::Acquire) {
            FrameFormat::Nv12
        } else {
            FrameFormat::I420
        }
    }

    fn acquire(&self) -> Option<Vec<u8>> {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return None;
        }
        state.free.pop()
    }

    /// Returns whether an older unencoded frame was dropped.
    fn offer(&self, frame: RawFrame) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return false;
        }
        let replaced = if let Some(old) = state.pending.replace(frame) {
            state.free.push(old.yuv);
            true
        } else {
            false
        };
        self.ready.notify_one();
        replaced
    }

    fn recv_timeout(&self, timeout: Duration) -> MailboxRecv {
        let mut state = self.state.lock().unwrap();
        loop {
            if state.closed {
                return MailboxRecv::Closed;
            }
            if let Some(frame) = state.pending.take() {
                return MailboxRecv::Frame(frame);
            }
            let (next, wait) = self.ready.wait_timeout(state, timeout).unwrap();
            state = next;
            if wait.timed_out() && !state.closed && state.pending.is_none() {
                return MailboxRecv::Idle;
            }
        }
    }

    #[cfg(test)]
    fn recv(&self, mut on_idle: impl FnMut()) -> Option<RawFrame> {
        loop {
            match self.recv_timeout(STATS_INTERVAL) {
                MailboxRecv::Frame(frame) => return Some(frame),
                MailboxRecv::Idle => on_idle(),
                MailboxRecv::Closed => return None,
            }
        }
    }

    fn recycle(&self, frame: RawFrame) {
        self.state.lock().unwrap().free.push(frame.yuv);
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        state.pending = None;
        self.ready.notify_all();
    }
}

enum MailboxRecv {
    Frame(RawFrame),
    Idle,
    Closed,
}

/// Dropping the capture handler (including after an error) wakes and joins
/// its encoder before the Windows capture thread finishes.
struct EncoderWorker {
    mailbox: Arc<LatestFrame>,
    thread: Option<JoinHandle<()>>,
}

impl EncoderWorker {
    fn start(flags: NativeFlags) -> Result<Self, BoxError> {
        let mailbox = Arc::new(LatestFrame::new());
        let worker_mailbox = mailbox.clone();
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("mistl-screen-encoder".into())
            .spawn(move || {
                match EncoderBackend::new(flags.encoder, flags.dimensions, flags.frame_rate) {
                    Ok(encoder) => {
                        encoder.announce(&worker_mailbox, &flags.stats);
                        if started_tx.send(Ok(())).is_ok() {
                            if let Err(error) = encode_loop(encoder, &worker_mailbox, flags) {
                                tracing::warn!(%error, "native capture encoder failed");
                            }
                        }
                    }
                    Err(error) => {
                        let _ = started_tx.send(Err(error));
                    }
                }
                worker_mailbox.close();
            })?;
        let worker = Self {
            mailbox,
            thread: Some(thread),
        };
        started_rx.recv()??;
        Ok(worker)
    }
}

impl Drop for EncoderWorker {
    fn drop(&mut self) {
        self.mailbox.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Leave a request pending during the cooldown so viewers get the next eligible frame.
struct KeyframeGate {
    requests: Option<mpsc::Receiver<()>>,
    last: Option<Instant>,
}

impl KeyframeGate {
    fn take(&mut self, now: Instant, resync: &AtomicBool) -> bool {
        if self
            .last
            .is_some_and(|last| now.duration_since(last) < Duration::from_millis(500))
        {
            return false;
        }
        let requested = self
            .requests
            .as_mut()
            .is_some_and(|rx| rx.try_recv().is_ok());
        if resync.swap(false, Ordering::Relaxed) || requested {
            self.last = Some(now);
            return true;
        }
        false
    }
}

fn encoder_config(frame_rate: u32) -> EncoderConfig {
    // Closed GOP twice the frame rate, matching the ffmpeg backend's cadence.
    let gop = frame_rate.saturating_mul(2).max(1);
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4)) as u16;
    let mut config = EncoderConfig::new()
        .bitrate(BitRate::from_bps(TARGET_BITRATE_BPS))
        .max_frame_rate(FrameRate::from_hz(frame_rate as f32))
        .rate_control_mode(RateControlMode::Bitrate)
        .usage_type(UsageType::ScreenContentRealTime)
        .intra_frame_period(IntraFramePeriod::from_num_frames(gop))
        // Screen-content mode forces scene detection on and both adaptive
        // quantization and camera background detection off in upstream.
        .scene_change_detect(true)
        .adaptive_quantization(false)
        .background_detection(false)
        // Prefer continuous screen updates: even ordinary desktop motion can
        // trigger skips below the target bitrate. The bitrate is a target,
        // not a ceiling, especially for high-detail full-frame changes.
        .skip_frames(false)
        .num_threads(threads);
    if threads > 1 {
        // openh264 0.9.3 otherwise explicitly selects SM_SINGLE_SLICE;
        // upstream InitSliceSettings caps the thread count to the slice
        // count. max_slice_len is the wrapper's only multi-slice option
        // (SM_SIZELIMITED_SLICE). Keep slices large to limit overhead; the
        // RTP packetizer already fragments NALs to the transport MTU.
        config = config.max_slice_len(16 * 1024);
    }
    config
}

enum EncoderBackend {
    Software(Encoder),
    Hardware(Box<MfEncoder>),
}

impl EncoderBackend {
    fn software(fps: u32) -> Result<Self> {
        Ok(Self::Software(Encoder::with_api_config(
            OpenH264API::from_source(),
            encoder_config(fps),
        )?))
    }

    fn new(mode: StreamEncoder, dimensions: (u32, u32), fps: u32) -> Result<Self> {
        if mode != StreamEncoder::Software {
            match MfEncoder::new(dimensions.0, dimensions.1, fps) {
                Ok(encoder) => return Ok(Self::Hardware(Box::new(encoder))),
                Err(error) if mode == StreamEncoder::Auto => {
                    tracing::warn!(%error, "hardware encoder unavailable; using OpenH264");
                }
                Err(error) => return Err(error.context("hardware H.264 encoder required")),
            }
        }
        Self::software(fps)
    }

    fn announce(&self, mailbox: &LatestFrame, stats: &SharedStats) {
        let (name, nv12) = match self {
            Self::Hardware(encoder) => (encoder.name(), true),
            Self::Software(_) => ("OpenH264", false),
        };
        mailbox.nv12.store(nv12, Ordering::Release);
        stats.lock().unwrap().encoder = name.into();
        tracing::info!(encoder = name, "native capture encoder selected");
    }

    fn has_pending(&self) -> bool {
        matches!(self, Self::Hardware(encoder) if encoder.has_pending())
    }

    fn poll(&mut self) -> Result<Option<MfOutput>> {
        match self {
            Self::Hardware(encoder) => encoder.poll(),
            Self::Software(_) => Ok(None),
        }
    }

    fn fallback(
        &mut self,
        flags: &NativeFlags,
        mailbox: &LatestFrame,
        error: anyhow::Error,
    ) -> Result<()> {
        if !matches!(self, Self::Hardware(_)) || flags.encoder != StreamEncoder::Auto {
            return Err(error);
        }
        tracing::warn!(%error, "hardware encode failed; switching to OpenH264");
        *self = Self::software(flags.frame_rate)?;
        self.announce(mailbox, &flags.stats);
        Ok(())
    }

    fn encode(
        &mut self,
        frame: &RawFrame,
        force_idr: bool,
        fps: u32,
        scratch: &mut Vec<u8>,
    ) -> Result<Option<MfOutput>> {
        match self {
            Self::Hardware(encoder) => {
                if encoder.dimensions() != (frame.width, frame.height) {
                    // A monitor mode change or window resize invalidates the configured MFT.
                    *encoder = Box::new(MfEncoder::new(
                        frame.width as u32,
                        frame.height as u32,
                        fps,
                    )?);
                }
                anyhow::ensure!(
                    frame.format == FrameFormat::Nv12,
                    "hardware encoder requires NV12"
                );
                encoder.submit(&frame.yuv, frame.capture_time, force_idr)?;
                encoder.poll()
            }
            Self::Software(encoder) => {
                let now = Instant::now();
                let pixels = frame.width * frame.height;
                // A callback may still be producing NV12 during fallback.
                let data = if frame.format == FrameFormat::Nv12 {
                    nv12_to_i420(&frame.yuv, pixels, scratch);
                    &scratch[..]
                } else {
                    &frame.yuv[..]
                };
                let (y, uv) = data.split_at(pixels);
                let (u, v) = uv.split_at(pixels / 4);
                let yuv = YUVSlices::new(
                    (y, u, v),
                    (frame.width, frame.height),
                    (frame.width, frame.width / 2, frame.width / 2),
                );
                if force_idr {
                    encoder.force_intra_frame();
                }
                let stream = encoder.encode(&yuv)?;
                let au = access_unit_from_stream(&stream, frame.capture_time);
                Ok(Some(MfOutput {
                    au,
                    latency: now.elapsed(),
                }))
            }
        }
    }
}

fn nv12_to_i420(nv12: &[u8], pixels: usize, i420: &mut Vec<u8>) {
    i420.resize(nv12.len(), 0);
    let (y, uv) = i420.split_at_mut(pixels);
    y.copy_from_slice(&nv12[..pixels]);
    let (u, v) = uv.split_at_mut(pixels / 4);
    for ((u, v), pair) in u.iter_mut().zip(v).zip(nv12[pixels..].chunks_exact(2)) {
        *u = pair[0];
        *v = pair[1];
    }
}

fn deliver_output(output: MfOutput, permit: mpsc::Permit<'_, EncodedAu>, stats: &SharedStats) {
    let mut stats = stats.lock().unwrap();
    stats.encode.record(output.latency);
    if output.au.frame.annex_b.is_empty() {
        stats.encoder_skipped += 1;
    } else {
        stats.encoded += 1;
        permit.send(output.au);
    }
    stats.report_if_due(Instant::now());
}

fn encode_loop(
    mut encoder: EncoderBackend,
    mailbox: &LatestFrame,
    mut flags: NativeFlags,
) -> Result<()> {
    let mut keyframes = KeyframeGate {
        requests: flags.requests.take(),
        last: None,
    };
    let mut encoded_once = false;
    let mut scratch = Vec::new();
    loop {
        // Output can arrive even if desktop capture is idle. Collect only
        // when the forwarder has room to preserve the prediction chain.
        if encoder.has_pending() {
            match flags.tx.try_reserve() {
                Ok(permit) => match encoder.poll() {
                    Ok(Some(output)) => {
                        encoded_once = true;
                        deliver_output(output, permit, &flags.stats);
                        continue;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        encoder.fallback(&flags, mailbox, error)?;
                        encoded_once = false;
                    }
                },
                Err(mpsc::error::TrySendError::Closed(())) => break,
                Err(mpsc::error::TrySendError::Full(())) => {}
            }
        }
        let wait = if encoder.has_pending() {
            Duration::from_millis(1)
        } else {
            STATS_INTERVAL
        };
        let frame = match mailbox.recv_timeout(wait) {
            MailboxRecv::Frame(frame) => frame,
            MailboxRecv::Closed => break,
            MailboxRecv::Idle => {
                flags.stats.lock().unwrap().report_if_due(Instant::now());
                continue;
            }
        };
        // Drop before encoding when the forwarder is backed up.
        let deadline = Instant::now() + FORWARD_RESERVE_GRACE;
        let reservation = loop {
            match flags.tx.try_reserve() {
                Err(mpsc::error::TrySendError::Full(())) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                result => break result,
            }
        };
        let permit = match reservation {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(())) => {
                mailbox.recycle(frame);
                let mut stats = flags.stats.lock().unwrap();
                stats.forward_full += 1;
                stats.report_if_due(Instant::now());
                continue;
            }
            Err(mpsc::error::TrySendError::Closed(())) => break,
        };
        let force = keyframes.take(Instant::now(), &flags.resync) && encoded_once;
        let output = match encoder.encode(&frame, force, flags.frame_rate, &mut scratch) {
            Ok(output) => output,
            Err(error) => {
                encoder.fallback(&flags, mailbox, error)?;
                // A fresh software encoder starts with an IDR. Retry the
                // same frame, deinterleaving NV12 on this thread if needed.
                encoder.encode(&frame, false, flags.frame_rate, &mut scratch)?
            }
        };
        mailbox.recycle(frame);
        if let Some(output) = output {
            encoded_once |= !output.au.frame.annex_b.is_empty();
            deliver_output(output, permit, &flags.stats);
        }
    }
    Ok(())
}

impl GraphicsCaptureApiHandler for Capturer {
    type Flags = NativeFlags;
    type Error = BoxError;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let frame_rate = ctx.flags.frame_rate;
        let max_width = ctx.flags.max_width;
        let stats = ctx.flags.stats.clone();
        Ok(Self {
            worker: EncoderWorker::start(ctx.flags)?,
            converter: BgraConverter::default(),
            stats,
            max_width,
            frame_interval: Duration::from_secs_f64(1.0 / f64::from(frame_rate)),
            next_frame_at: None,
            capture_clock: CaptureClock::default(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let now = Instant::now();
        let width = frame.width();
        let height = frame.height();
        // Keep a deadline rather than resetting the timer to each arrival
        // (which would round 30fps down to 20fps on a jittery 60Hz source).
        // While the encoder is busy, at most one target-paced frame waits;
        // another eligible arrival replaces it rather than growing a queue.
        // WGC and compositor callbacks have a little scheduling jitter.
        // Accept frames just ahead of the deadline without moving the
        // deadline itself (otherwise a 30 Hz window can fall to 15 Hz).
        let jitter = self.frame_interval / 8;
        let paced = self.next_frame_at.is_some_and(|next| now + jitter < next);
        {
            let mut stats = self.stats.lock().unwrap();
            stats.report_if_due(now);
            stats.arrived += 1;
            if paced || width < 2 || height < 2 {
                stats.paced_or_invalid += 1;
                return Ok(());
            }
        }
        let Some(mut yuv) = self.worker.mailbox.acquire() else {
            // The three-buffer pool always has room for a single producer
            // while the worker is running.
            return Err("native capture encoder is no longer running".into());
        };
        let next = self.next_frame_at.unwrap_or(now) + self.frame_interval;
        self.next_frame_at = Some(if next <= now {
            now + self.frame_interval
        } else {
            next
        });
        let capture_time = self
            .capture_clock
            .time(now, frame.timestamp().ok().map(|ts| ts.Duration));

        let map_start = Instant::now();
        let mut buffer = frame.buffer()?;
        let row_pitch = buffer.row_pitch();
        let raw: &[u8] = &*buffer.as_raw_buffer();
        let map_elapsed = map_start.elapsed();

        let convert_start = Instant::now();
        let (out_w, out_h) = scaled_dimensions(width, height, self.max_width);
        let format = self.worker.mailbox.format();
        self.converter.convert(
            raw, width, height, row_pitch, out_w, out_h, &mut yuv, format,
        );
        let convert_elapsed = convert_start.elapsed();
        let replaced = self.worker.mailbox.offer(RawFrame {
            format,
            yuv,
            width: out_w as usize,
            height: out_h as usize,
            capture_time,
        });
        {
            let mut stats = self.stats.lock().unwrap();
            stats.map.record(map_elapsed);
            stats.convert.record(convert_elapsed);
            stats.replaced += u64::from(replaced);
        }
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        tracing::info!("native capture target closed; stopping capture");
        self.worker.mailbox.close();
        Ok(())
    }
}

/// Extracts an [`EncodedAu`] from one `encode()` call's output: every NAL
/// across every layer, concatenated in order (already Annex-B start-code
/// prefixed by OpenH264), plus the SPS/PPS bytes if this access unit
/// contained them (only true on IDR frames).
fn access_unit_from_stream(stream: &EncodedBitStream<'_>, capture_time: Duration) -> EncodedAu {
    let mut au = Vec::new();
    let mut sps = None;
    let mut pps = None;
    let mut is_idr = false;

    for l in 0..stream.num_layers() {
        let Some(layer) = stream.layer(l) else {
            continue;
        };
        for n in 0..layer.nal_count() {
            let Some(nal) = layer.nal_unit(n) else {
                continue;
            };
            au.extend_from_slice(nal);

            match nal_type(nal) {
                Some(NAL_TYPE_SPS) => sps = nal_payload(nal).map(<[u8]>::to_vec),
                Some(NAL_TYPE_PPS) => pps = nal_payload(nal).map(<[u8]>::to_vec),
                Some(5) => is_idr = true,
                _ => {}
            }
        }
    }

    EncodedAu {
        frame: CapturedAu {
            annex_b: au.into(),
            capture_time,
            is_idr,
        },
        sps,
        pps,
    }
}

fn nal_payload(nal: &[u8]) -> Option<&[u8]> {
    nal.strip_prefix(&[0, 0, 0, 1])
        .or_else(|| nal.strip_prefix(&[0, 0, 1]))
}

fn nal_type(nal: &[u8]) -> Option<u8> {
    nal_payload(nal)?.first().map(|header| header & 0x1F)
}

fn find_start_code(data: &[u8]) -> Option<(usize, usize)> {
    let end = data.windows(3).position(|bytes| bytes == [0, 0, 1])?;
    if end > 0 && data[end - 1] == 0 {
        Some((end - 1, 4))
    } else {
        Some((end, 3))
    }
}

/// Split Annex-B into NAL payloads without their three- or four-byte
/// start codes. Ignore empty NALs and leading/trailing zero padding.
pub(super) fn annex_b_nals(mut data: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        loop {
            let (start, len) = find_start_code(data)?;
            data = &data[start + len..];
            let end = find_start_code(data).map_or(data.len(), |(offset, _)| offset);
            let (nal, remaining) = data.split_at(end);
            data = remaining;
            let len = nal.iter().rposition(|byte| *byte != 0).map_or(0, |i| i + 1);
            if len != 0 {
                return Some(&nal[..len]);
            }
        }
    })
}

/// Computes output dimensions after downscaling `width`x`height` so the
/// width doesn't exceed `max_width` (`0` meaning "no limit"), preserving
/// aspect ratio and rounding both dimensions down to the nearest even number
/// (required by the encoder's 4:2:0 macroblocks).
fn scaled_dimensions(width: u32, height: u32, max_width: u32) -> (u32, u32) {
    if max_width == 0 || width <= max_width {
        return (even_floor(width), even_floor(height));
    }

    let scale = f64::from(max_width) / f64::from(width);
    let out_h = ((f64::from(height) * scale).round() as u32).max(2);
    (even_floor(max_width), even_floor(out_h))
}

fn even_floor(n: u32) -> u32 {
    if n < 2 { 2 } else { n & !1 }
}

/// Converts a BGRA8 frame buffer (row stride `stride` bytes, which may
/// exceed `width * 4` because of D3D texture row padding -- see
/// [`windows_capture::frame::FrameBuffer::has_padding`]) into an I420 or NV12
/// (YUV 4:2:0) buffer sized `(out_w, out_h)`, resampling with
/// nearest-neighbor when downscaling and averaging the 2x2 luma block under
/// each chroma sample. A fast, simple filter is enough for v0.2 (the encoder
/// already discards most fine detail at real-time screen-share bitrates).
///
/// Luma/chroma use the BT.601 studio-range integer coefficients, the same
/// ones `openh264`'s own `formats::rgb2yuv::write_yuv_scalar` uses, so this
/// hand-rolled conversion stays numerically consistent with the crate's
/// built-in (but RGB8-only, not BGRA-capable at full speed) helpers.
#[derive(Default)]
struct BgraConverter {
    dimensions: (usize, usize, usize, usize),
    x_pairs: Vec<[usize; 2]>,
    row_pairs: Vec<[usize; 2]>,
}

impl BgraConverter {
    #[cfg(test)]
    fn bgra_to_i420(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        stride: u32,
        out_w: u32,
        out_h: u32,
        yuv: &mut Vec<u8>,
    ) {
        self.convert(
            bgra,
            width,
            height,
            stride,
            out_w,
            out_h,
            yuv,
            FrameFormat::I420,
        );
    }

    fn convert(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        stride: u32,
        out_w: u32,
        out_h: u32,
        yuv: &mut Vec<u8>,
        format: FrameFormat,
    ) {
        let (width, height, stride) = (width as usize, height as usize, stride as usize);
        let (out_w, out_h) = (out_w as usize, out_h as usize);
        let identity = (width, height) == (out_w, out_h);
        let dimensions = (width, height, out_w, out_h);
        if self.dimensions != dimensions {
            self.dimensions = dimensions;
            self.x_pairs.clear();
            self.row_pairs.clear();
            if !identity {
                self.x_pairs.extend(
                    (0..out_w)
                        .step_by(2)
                        .map(|x| [x * width / out_w * 4, (x + 1) * width / out_w * 4]),
                );
                self.row_pairs.extend(
                    (0..out_h)
                        .step_by(2)
                        .map(|y| [y * height / out_h, (y + 1) * height / out_h]),
                );
            }
        }

        let pixels = out_w * out_h;
        yuv.resize(pixels * 3 / 2, 0);
        let (y_plane, uv_plane) = yuv.split_at_mut(pixels);
        match format {
            FrameFormat::I420 => {
                let (u, v) = uv_plane.split_at_mut(pixels / 4);
                self.convert_rows(
                    bgra,
                    width,
                    stride,
                    out_w,
                    identity,
                    y_plane,
                    u.iter_mut().zip(v),
                );
            }
            FrameFormat::Nv12 => {
                let chroma = uv_plane.chunks_exact_mut(2).map(|pair| {
                    let (u, v) = pair.split_at_mut(1);
                    (&mut u[0], &mut v[0])
                });
                self.convert_rows(bgra, width, stride, out_w, identity, y_plane, chroma);
            }
        }
    }

    fn convert_rows<'a>(
        &self,
        bgra: &[u8],
        width: usize,
        stride: usize,
        out_w: usize,
        identity: bool,
        y_plane: &mut [u8],
        mut chroma: impl Iterator<Item = (&'a mut u8, &'a mut u8)>,
    ) {
        for (cy, ys) in y_plane.chunks_exact_mut(out_w * 2).enumerate() {
            let [sy0, sy1] = if identity {
                [cy * 2, cy * 2 + 1]
            } else {
                self.row_pairs[cy]
            };
            let row0 = &bgra[sy0 * stride..sy0 * stride + width * 4];
            let row1 = &bgra[sy1 * stride..sy1 * stride + width * 4];
            let (y0, y1) = ys.split_at_mut(out_w);
            let output = y0
                .chunks_exact_mut(2)
                .zip(y1.chunks_exact_mut(2))
                .zip(chroma.by_ref().take(out_w / 2));
            if identity {
                // Consecutive pixels, with no index lookup or resampling.
                for ((a, b), ((y0, y1), (u, v))) in
                    row0.chunks_exact(8).zip(row1.chunks_exact(8)).zip(output)
                {
                    write_block(
                        pixel(a),
                        pixel(&a[4..]),
                        pixel(b),
                        pixel(&b[4..]),
                        y0,
                        y1,
                        u,
                        v,
                    );
                }
            } else {
                for (&[x0, x1], ((y0, y1), (u, v))) in self.x_pairs.iter().zip(output) {
                    write_block(
                        pixel(&row0[x0..]),
                        pixel(&row0[x1..]),
                        pixel(&row1[x0..]),
                        pixel(&row1[x1..]),
                        y0,
                        y1,
                        u,
                        v,
                    );
                }
            }
        }
    }
}

#[inline]
fn pixel(bgra: &[u8]) -> [i32; 3] {
    [i32::from(bgra[2]), i32::from(bgra[1]), i32::from(bgra[0])]
}

#[inline]
fn luma([r, g, b]: [i32; 3]) -> u8 {
    (((66 * r + 129 * g + 25 * b) >> 8) + 16) as u8
}

#[inline]
fn write_block(
    a: [i32; 3],
    b: [i32; 3],
    c: [i32; 3],
    d: [i32; 3],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut u8,
    v: &mut u8,
) {
    y0[0] = luma(a);
    y0[1] = luma(b);
    y1[0] = luma(c);
    y1[1] = luma(d);
    // All sums are nonnegative, so shifts preserve the original integer
    // averaging (including truncation before the chroma coefficients).
    let r = (a[0] + b[0] + c[0] + d[0]) >> 2;
    let g = (a[1] + b[1] + c[1] + d[1]) >> 2;
    let b = (a[2] + b[2] + c[2] + d[2]) >> 2;
    // BT.601 studio-range coefficients cannot produce values outside u8.
    *u = (((-38 * r + 112 * b - 74 * g) >> 8) + 128) as u8;
    *v = (((112 * r - 18 * b - 94 * g) >> 8) + 128) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bgra_to_i420(
        bgra: &[u8],
        width: u32,
        height: u32,
        stride: u32,
        out_w: u32,
        out_h: u32,
    ) -> Vec<u8> {
        let mut yuv = Vec::new();
        BgraConverter::default().bgra_to_i420(bgra, width, height, stride, out_w, out_h, &mut yuv);
        yuv
    }

    fn solid_bgra(b: u8, g: u8, r: u8, width: u32, height: u32) -> Vec<u8> {
        let mut buf = vec![0u8; (width * height * 4) as usize];
        for px in buf.chunks_exact_mut(4) {
            px[0] = b;
            px[1] = g;
            px[2] = r;
            px[3] = 255;
        }
        buf
    }

    #[test]
    fn encoder_does_not_skip_high_detail_frames() {
        let (w, h) = (320usize, 180usize);
        let mut encoder =
            Encoder::with_api_config(OpenH264API::from_source(), encoder_config(30)).unwrap();
        let mut converter = BgraConverter::default();
        let mut bgra = vec![255; w * h * 4];
        let mut yuv = Vec::new();
        let mut seed = 1u32;
        for i in 0..30 {
            // Deterministic full-frame changes exercise the rate-control skip
            // path even at this small resolution.
            for pixel in bgra.chunks_exact_mut(4) {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                pixel[..3].copy_from_slice(&seed.to_le_bytes()[..3]);
            }
            converter.bgra_to_i420(
                &bgra,
                w as u32,
                h as u32,
                (w * 4) as u32,
                w as u32,
                h as u32,
                &mut yuv,
            );
            let (y, uv) = yuv.split_at(w * h);
            let (u, v) = uv.split_at(w * h / 4);
            let src = YUVSlices::new((y, u, v), (w, h), (w, w / 2, w / 2));
            let unit = access_unit_from_stream(
                &encoder.encode(&src).unwrap(),
                Duration::from_millis(i * 33),
            );
            assert!(!unit.frame.annex_b.is_empty(), "encoder skipped frame {i}");
        }
    }

    #[test]
    fn bgra_to_i420_matches_bt601_reference_values() {
        // Red matches openh264's own formats::yuv test for pure red
        // (255,0,0): y=81, u=90, v=239 -- confirms our hand-rolled
        // coefficients agree with the crate's built-in RGB8->YUV conversion.
        // White and black are the degenerate full-luma-range cases.
        let cases: [(&str, u8, u8, u8, u8, u8, u8); 3] = [
            ("white", 255, 255, 255, 235, 128, 128),
            ("black", 0, 0, 0, 16, 128, 128),
            ("red", 0, 0, 255, 81, 90, 239),
        ];
        for (name, b, g, r, expected_y, expected_u, expected_v) in cases {
            let bgra = solid_bgra(b, g, r, 2, 2);
            let yuv = bgra_to_i420(&bgra, 2, 2, 2 * 4, 2, 2);
            assert_eq!(
                &yuv[0..4],
                &[expected_y, expected_y, expected_y, expected_y],
                "{name}: unexpected luma"
            );
            assert_eq!(yuv[4], expected_u, "{name}: unexpected U chroma");
            assert_eq!(yuv[5], expected_v, "{name}: unexpected V chroma");
        }
    }

    #[test]
    fn bgra_to_i420_handles_row_padding() {
        // 2x2 image padded to a 16-byte stride (D3D staging textures are
        // frequently padded past `width * 4`).
        let (width, height, stride) = (2u32, 2u32, 16u32);
        let mut bgra = vec![0u8; (stride * height) as usize];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let base = y * stride as usize + x * 4;
                bgra[base] = 0; // B
                bgra[base + 1] = 0; // G
                bgra[base + 2] = 255; // R
                bgra[base + 3] = 255; // A
            }
        }
        let yuv = bgra_to_i420(&bgra, width, height, stride, width, height);
        assert_eq!(&yuv[0..4], &[81, 81, 81, 81]);
    }

    #[test]
    fn scaled_dimensions_preserves_aspect_and_forces_even() {
        assert_eq!(scaled_dimensions(3840, 2160, 1920), (1920, 1080));
        assert_eq!(scaled_dimensions(1920, 1080, 1920), (1920, 1080));
        assert_eq!(scaled_dimensions(1921, 1081, 1921), (1920, 1080));
        assert_eq!(scaled_dimensions(2561, 1441, 1920), (1920, 1080));
    }

    #[test]
    fn keyframe_request_inside_cooldown_is_deferred() {
        let (tx, rx) = mpsc::channel(1);
        let mut gate = KeyframeGate {
            requests: Some(rx),
            last: None,
        };
        let resync = AtomicBool::new(false);
        let start = Instant::now();
        assert!(!gate.take(start, &resync));
        tx.try_send(()).unwrap();
        assert!(gate.take(start, &resync));
        tx.try_send(()).unwrap();
        resync.store(true, Ordering::Relaxed);
        assert!(!gate.take(start + Duration::from_millis(499), &resync));
        assert!(resync.load(Ordering::Relaxed));
        assert!(gate.take(start + Duration::from_millis(500), &resync));
        assert!(!gate.take(start + Duration::from_secs(1), &resync));
    }

    #[test]
    fn capture_rtp_clock_uses_elapsed_time_and_is_strictly_increasing() {
        let mut clock = CaptureRtpClock::default();
        let first = Duration::from_secs(100);
        assert_eq!(clock.timestamp(first), 0);
        assert_eq!(clock.timestamp(first + Duration::from_millis(133)), 11_970);
        assert_eq!(clock.timestamp(first + Duration::from_millis(133)), 11_971);
        assert_eq!(clock.timestamp(first + Duration::from_millis(100)), 11_972);
        assert_eq!(clock.timestamp(first + Duration::from_secs(1)), 90_000);
    }

    #[test]
    fn capture_rtp_clock_wraps_at_u32_boundary() {
        let mut clock = CaptureRtpClock::default();
        assert_eq!(clock.timestamp(Duration::ZERO), 0);
        // Ceil to the nearest nanosecond so truncation lands on the exact tick.
        let before_wrap =
            Duration::from_nanos((u64::from(u32::MAX) * 1_000_000_000).div_ceil(90_000));
        assert_eq!(clock.timestamp(before_wrap), u32::MAX);
        assert_eq!(clock.timestamp(before_wrap), 0);
        assert_eq!(clock.timestamp(before_wrap + Duration::from_millis(1)), 89);

        let mut clock = CaptureRtpClock::default();
        assert_eq!(clock.timestamp(Duration::ZERO), 0);
        let full_cycle =
            Duration::from_nanos(((u64::from(u32::MAX) + 1) * 1_000_000_000).div_ceil(90_000));
        assert_eq!(clock.timestamp(full_cycle), 1);
    }

    #[test]
    fn capture_clock_prefers_source_timestamp_over_arrival_jitter() {
        let mut clock = CaptureClock::default();
        let start = Instant::now();
        assert_eq!(clock.time(start, Some(10_000)), Duration::ZERO);
        assert_eq!(
            clock.time(start + Duration::from_millis(100), Some(340_000)),
            Duration::from_millis(33),
        );
        assert_eq!(
            clock.time(start + Duration::from_millis(133), None),
            Duration::from_millis(66),
        );
    }

    fn mailbox_frame(mailbox: &LatestFrame, ms: u64) -> RawFrame {
        let mut yuv = mailbox.acquire().expect("free buffer");
        yuv.resize(6, 0);
        RawFrame {
            format: FrameFormat::I420,
            yuv,
            width: 2,
            height: 2,
            capture_time: Duration::from_millis(ms),
        }
    }

    #[test]
    fn mailbox_replaces_pending_frame_and_recycles_buffers() {
        let mailbox = LatestFrame::new();
        assert!(!mailbox.offer(mailbox_frame(&mailbox, 1)));
        let encoding = mailbox.recv(|| {}).unwrap();
        assert!(!mailbox.offer(mailbox_frame(&mailbox, 2)));
        assert!(mailbox.offer(mailbox_frame(&mailbox, 3)));
        assert!(mailbox.offer(mailbox_frame(&mailbox, 4)));
        let latest = mailbox.recv(|| {}).unwrap();
        assert_eq!(latest.capture_time, Duration::from_millis(4));
        mailbox.recycle(encoding);
        mailbox.recycle(latest);
        assert_eq!(mailbox.state.lock().unwrap().free.len(), 3);
        assert!(!mailbox.offer(mailbox_frame(&mailbox, 5)));
        mailbox.close();
        assert!(mailbox.recv(|| {}).is_none());
        assert!(mailbox.acquire().is_none());
    }

    #[test]
    fn share_queue_drops_until_next_idr_after_backpressure() {
        let (tx, mut rx) = mpsc::channel(AU_QUEUE_CAPACITY);
        let resync = AtomicBool::new(false);
        let mut waiting = false;
        let mut frame = CapturedAu {
            annex_b: bytes::Bytes::from_static(&[0, 0, 0, 1, 0x65]),
            capture_time: Duration::ZERO,
            is_idr: true,
        };
        assert!(!forward_share_frame(&tx, &frame, &mut waiting, &resync));
        frame.is_idr = false;
        assert!(forward_share_frame(&tx, &frame, &mut waiting, &resync));
        assert!(waiting);
        assert!(resync.swap(false, Ordering::Relaxed));
        assert!(rx.try_recv().unwrap().is_idr);
        // Even with room in the queue, a P frame cannot repair the loss.
        assert!(forward_share_frame(&tx, &frame, &mut waiting, &resync));
        assert!(rx.try_recv().is_err());
        frame.is_idr = true;
        assert!(!forward_share_frame(&tx, &frame, &mut waiting, &resync));
        assert!(!waiting);
        assert!(rx.try_recv().unwrap().is_idr);
        frame.is_idr = false;
        assert!(!forward_share_frame(&tx, &frame, &mut waiting, &resync));
        assert!(!rx.try_recv().unwrap().is_idr);
    }

    #[tokio::test]
    async fn encoder_worker_drops_before_encoding_when_forward_queue_is_full() {
        use openh264::formats::YUVSource;

        let (tx, mut rx) = mpsc::channel(AU_QUEUE_CAPACITY);
        tx.try_send(EncodedAu {
            frame: CapturedAu {
                annex_b: bytes::Bytes::new(),
                capture_time: Duration::ZERO,
                is_idr: false,
            },
            sps: None,
            pps: None,
        })
        .ok()
        .expect("fill the forward queue");
        let stats = Arc::new(Mutex::new(CaptureStats::new(Instant::now())));
        let worker = EncoderWorker::start(NativeFlags {
            requests: None,
            frame_rate: 30,
            max_width: 640,
            encoder: StreamEncoder::Software,
            dimensions: (640, 360),
            tx,
            stats: stats.clone(),
            resync: Arc::new(AtomicBool::new(false)),
        })
        .unwrap();
        let frame = |ms| {
            let mut yuv = worker.mailbox.acquire().unwrap();
            yuv.resize(640 * 360 * 3 / 2, 128);
            RawFrame {
                format: FrameFormat::I420,
                yuv,
                width: 640,
                height: 360,
                capture_time: Duration::from_millis(ms),
            }
        };
        worker.mailbox.offer(frame(33));
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if stats.lock().unwrap().forward_full == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(stats.lock().unwrap().encoded, 0);
        rx.try_recv().unwrap();

        worker.mailbox.offer(frame(66));
        let unit = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unit.frame.capture_time, Duration::from_millis(66));
        assert!(unit.frame.is_idr);
        assert!(unit.sps.is_some() && unit.pps.is_some());
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        let decoded = decoder.decode(&unit.frame.annex_b).unwrap().unwrap();
        assert_eq!(decoded.dimensions(), (640, 360));
        drop(worker);
        assert!(rx.recv().await.is_none());
    }

    #[test]
    fn converter_reuses_buffers_and_downscales_exactly() {
        let mut converter = BgraConverter::default();
        let mut yuv = Vec::new();
        let mut bgra = vec![0; 24 * 4]; // 5x4 with 4 bytes of row padding
        // For 5x4 -> 2x2, nearest-neighbor samples (0,0), (2,0),
        // (0,2), (2,2): red, green, blue, white.
        for (offset, color) in [
            (0, [0, 0, 255]),
            (8, [0, 255, 0]),
            (48, [255, 0, 0]),
            (56, [255, 255, 255]),
        ] {
            bgra[offset..offset + 3].copy_from_slice(&color);
        }
        converter.bgra_to_i420(&bgra, 5, 4, 24, 2, 2, &mut yuv);
        assert_eq!(yuv, [81, 144, 40, 235, 128, 128]);
        let ptr = yuv.as_ptr();
        let map_ptr = converter.x_pairs.as_ptr();
        converter.bgra_to_i420(&bgra, 5, 4, 24, 2, 2, &mut yuv);
        assert_eq!(yuv.as_ptr(), ptr);
        assert_eq!(converter.x_pairs.as_ptr(), map_ptr);
        converter.bgra_to_i420(&solid_bgra(0, 0, 255, 2, 2), 2, 2, 8, 2, 2, &mut yuv);
        assert_eq!(yuv, [81, 81, 81, 81, 90, 239]);
    }

    #[test]
    fn scaled_dimensions_passthrough_when_under_max_width() {
        assert_eq!(scaled_dimensions(1280, 720, 1920), (1280, 720));
    }

    fn verify_encoder_resize(mode: StreamEncoder) {
        use openh264::formats::YUVSource;

        let mut encoder = EncoderBackend::new(mode, (640, 360), 30).unwrap();
        let mut scratch = Vec::new();
        let mut decoder = openh264::decoder::Decoder::new().unwrap();
        let format = if mode == StreamEncoder::Hardware {
            FrameFormat::Nv12
        } else {
            FrameFormat::I420
        };
        for (index, (width, height)) in [(640, 360), (320, 180), (640, 360)].into_iter().enumerate()
        {
            let frame = RawFrame {
                format,
                yuv: vec![128; width * height * 3 / 2],
                width,
                height,
                capture_time: Duration::from_millis(index as u64 * 33),
            };
            let mut output = encoder.encode(&frame, false, 30, &mut scratch).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while output.is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
                output = encoder.poll().unwrap();
            }
            let unit = output.expect("encoder output after resize").au;
            assert!(unit.frame.is_idr && unit.sps.is_some() && unit.pps.is_some());
            let decoded = decoder.decode(&unit.frame.annex_b).unwrap().unwrap();
            assert_eq!(decoded.dimensions(), (width, height));
        }
    }

    #[test]
    fn software_encoder_handles_resize() {
        verify_encoder_resize(StreamEncoder::Software);
    }

    #[test]
    fn capture_mta_survives_worker_restarts() {
        use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
        use windows_capture::graphics_capture_api::GraphicsCaptureApi;

        ensure_capture_mta().unwrap();
        // Exercise the same cached WinRT factory that WGC checks at session
        // startup, without capturing any desktop content. Every worker has
        // its own apartment and releases it before the next one starts.
        for _ in 0..3 {
            std::thread::spawn(|| {
                unsafe { RoInitialize(RO_INIT_MULTITHREADED).unwrap() };
                let supported = GraphicsCaptureApi::is_supported();
                unsafe { RoUninitialize() };
                supported.unwrap();
            })
            .join()
            .unwrap();
        }
    }

    #[test]
    #[ignore = "requires a Windows hardware H.264 encoder"]
    fn hardware_encoder_handles_resize() {
        verify_encoder_resize(StreamEncoder::Hardware);
    }

    #[test]
    fn nv12_conversion_matches_i420() {
        let mut converter = BgraConverter::default();
        let bgra: Vec<u8> = (0..8 * 6 * 4).map(|i| (i * 37) as u8).collect();
        for (width, height, stride, out_w, out_h) in [(8, 6, 32, 8, 6), (7, 6, 32, 4, 2)] {
            let mut i420 = Vec::new();
            let mut nv12 = Vec::new();
            converter.convert(
                &bgra,
                width,
                height,
                stride,
                out_w,
                out_h,
                &mut i420,
                FrameFormat::I420,
            );
            converter.convert(
                &bgra,
                width,
                height,
                stride,
                out_w,
                out_h,
                &mut nv12,
                FrameFormat::Nv12,
            );
            let pixels = (out_w * out_h) as usize;
            assert_eq!(&i420[..pixels], &nv12[..pixels]);
            for (i, pair) in nv12[pixels..].chunks_exact(2).enumerate() {
                assert_eq!(pair, &[i420[pixels + i], i420[pixels + pixels / 4 + i]]);
            }
            let mut roundtrip = Vec::new();
            nv12_to_i420(&nv12, pixels, &mut roundtrip);
            assert_eq!(roundtrip, i420);
        }
    }

    #[test]
    fn annex_b_split_handles_mixed_start_codes() {
        let data = [
            0, 0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 0, 0, 3, 1, 0, 0, 1,
        ];
        assert_eq!(
            annex_b_nals(&data).collect::<Vec<_>>(),
            [&[0x67, 1][..], &[0x68, 2], &[0x65, 0, 0, 3, 1]]
        );
        assert_eq!(nal_type(&[0, 0, 1, 0x65]), Some(5));
        assert_eq!(nal_type(&[0x65, 0, 0, 0, 1]), None);
    }

    #[test]
    fn nal_type_reads_header_after_start_code() {
        assert_eq!(nal_type(&[0, 0, 0, 1, 0x67]), Some(NAL_TYPE_SPS));
        assert_eq!(nal_type(&[0, 0, 0, 1, 0x68]), Some(NAL_TYPE_PPS));
        assert_eq!(nal_type(&[0, 0, 0, 1, 0x65]), Some(5)); // IDR slice, not SPS/PPS
        assert_eq!(nal_type(&[0, 0, 0, 1]), None); // no header byte present
    }
}
