use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use serde_json::json;
use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame as WgcFrame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::settings::*;
use windows_capture::window::Window;

use crate::bands::{self, Pixels, Roi};
use crate::{Frame, Message, Stamp, event};

struct Flags {
    tx: SyncSender<Message>,
    start: Instant,
    deadline: Instant,
    roi: Option<Roi>,
}

struct Capture {
    flags: Flags,
    found: Option<Roi>,
    last_search: Option<Instant>,
    failed: u32,
}

impl GraphicsCaptureApiHandler for Capture {
    type Flags = Flags;
    type Error = anyhow::Error;

    fn new(ctx: Context<Flags>) -> Result<Self> {
        Ok(Self {
            flags: ctx.flags,
            found: None,
            last_search: None,
            failed: 0,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut WgcFrame,
        control: InternalCaptureControl,
    ) -> Result<()> {
        let stamp = Stamp::now(self.flags.start);
        if Instant::now() >= self.flags.deadline {
            control.stop();
            return Ok(());
        }
        let (w, h) = (frame.width(), frame.height());
        let mut buffer = frame.buffer().context("map WGC frame")?;
        let stride = buffer.row_pitch() as i32;
        let p = Pixels::new(buffer.as_raw_buffer(), w, h, stride, 4)?;
        let (roi, bands) = if let Some(r) = self.flags.roi {
            // A resized window may temporarily not contain the supplied ROI.
            (Some(r), bands::decode(&p, r))
        } else {
            let mut decoded = self
                .found
                .and_then(|r| bands::decode(&p, r))
                .filter(|b| bands::latency_ms(b.clock_low32, stamp.received_at).abs() <= 300_000);
            if decoded.is_some() {
                self.failed = 0;
            } else {
                self.failed += 1;
                // Searching the whole scene is expensive. Cache the rectangle;
                // reacquire on repeated failures, at most twice per second.
                if self
                    .last_search
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
                    && (self.found.is_none() || self.failed >= 3)
                {
                    self.last_search = Some(Instant::now());
                    if let Some((r, b)) = bands::locate(&p, Some(stamp.received_at)) {
                        if self.found != Some(r) {
                            event(
                                &self.flags.tx,
                                self.flags.start,
                                "located",
                                json!({"roi":r}),
                                false,
                            );
                        }
                        self.found = Some(r);
                        decoded = Some(b);
                        self.failed = 0;
                    }
                }
            }
            (self.found, decoded)
        };
        if self
            .flags
            .tx
            .send(Message::Frame(Frame {
                stamp,
                w,
                h,
                pts_time: None,
                bands,
                roi,
            }))
            .is_err()
        {
            control.stop();
        }
        Ok(())
    }

    fn on_closed(&mut self) -> Result<()> {
        event(
            &self.flags.tx,
            self.flags.start,
            "windowClosed",
            json!({}),
            false,
        );
        Ok(())
    }
}

pub fn run(
    title: &str,
    roi: Option<Roi>,
    start: Instant,
    deadline: Instant,
    tx: SyncSender<Message>,
) -> Result<()> {
    anyhow::ensure!(!title.is_empty(), "title must not be empty");
    let title_lower = title.to_lowercase();
    let mut candidates = Window::enumerate()?.into_iter().filter(|w| {
        w.title()
            .is_ok_and(|s| s.to_lowercase().contains(&title_lower))
    });
    let window = candidates
        .next()
        .context("no capturable window matched the title")?;
    anyhow::ensure!(
        candidates.next().is_none(),
        "multiple windows matched, use a more specific title"
    );
    event(
        &tx,
        start,
        "windowSelected",
        json!({"title":window.title()?}),
        false,
    );
    let settings = Settings::new(
        window,
        CursorCaptureSettings::WithoutCursor,
        DrawBorderSettings::Default,
        SecondaryWindowSettings::Exclude,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        Flags {
            tx,
            start,
            deadline,
            roi,
        },
    );
    let capture = Capture::start_free_threaded(settings).context("start WGC")?;
    while !capture.is_finished() && Instant::now() < deadline {
        std::thread::sleep(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(20)),
        );
    }
    if capture.is_finished() {
        capture.wait().context("WGC capture ended")?;
    } else {
        capture.stop().context("stop WGC")?;
    }
    Ok(())
}
