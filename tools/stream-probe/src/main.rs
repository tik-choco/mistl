mod bands;
#[cfg(windows)]
mod mf;
#[cfg(windows)]
mod window;

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use bands::{Bands, Pixels, Roi};
use clap::{Parser, Subcommand};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Parser)]
#[command(about = "Measure Media Foundation decode and visible video frame identity")]
struct Cli {
    #[command(subcommand)]
    command: Command,
    /// JSONL output (default: stdout)
    #[arg(long, global = true)]
    out: Option<PathBuf>,
    /// Wall-clock measurement deadline, including startup
    #[arg(long, global = true, default_value_t = 10.0)]
    duration: f64,
}

#[derive(Subcommand)]
enum Command {
    /// Use the native Media Foundation URL source and H.264 decoder (Windows).
    MfRtsp {
        url: String,
        /// Request low-latency processing on the Source Reader.
        #[arg(long)]
        low_latency: bool,
        /// Network source startup buffering in seconds (0 disables buffer management).
        #[arg(long, value_parser = clap::value_parser!(i32).range(0..))]
        buffer_secs: Option<i32>,
    },
    /// Capture a top-level window using Windows Graphics Capture.
    Window {
        #[arg(long)]
        title: String,
        /// Full video rectangle (not just the two bands), in captured pixels
        #[arg(long)]
        roi: Option<Roi>,
    },
    /// Read a PNG once; by default the entire image is the video rectangle.
    DecodeImage {
        png: PathBuf,
        #[arg(long, conflicts_with = "auto")]
        roi: Option<Roi>,
        /// Try to locate an embedded video rectangle
        #[arg(long)]
        auto: bool,
    },
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Stamp {
    received_at: u64,
    monotonic_ms: f64,
}

impl Stamp {
    pub fn now(start: Instant) -> Self {
        Self {
            received_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            monotonic_ms: start.elapsed().as_secs_f64() * 1000.,
        }
    }
}

pub struct Frame {
    stamp: Stamp,
    w: u32,
    h: u32,
    pts_time: Option<f64>,
    bands: Option<Bands>,
    roi: Option<Roi>,
}

enum Message {
    Frame(Frame),
    Event {
        stamp: Stamp,
        name: &'static str,
        detail: Value,
        error: bool,
    },
    Done,
}

fn event(tx: &SyncSender<Message>, start: Instant, name: &'static str, detail: Value, error: bool) {
    let _ = tx.send(Message::Event {
        stamp: Stamp::now(start),
        name,
        detail,
        error,
    });
}

fn line(out: &mut dyn Write, record: Value) -> Result<()> {
    serde_json::to_writer(&mut *out, &record)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

fn frame_record(f: &Frame, mode: &str) -> Value {
    json!({
        "type": "frame", "mode": mode,
        "receivedAt": f.stamp.received_at, "monotonicMs": f.stamp.monotonic_ms,
        "w": f.w, "h": f.h, "ptsTime": f.pts_time,
        "counter": f.bands.map(|b| b.counter),
        "clockLow32": f.bands.map(|b| b.clock_low32),
        "latencyMs": f.bands.filter(|_| mode != "decode-image").map(|b| bands::latency_ms(b.clock_low32, f.stamp.received_at)),
        "roi": f.roi,
    })
}

fn event_record(mode: &str, stamp: Stamp, name: &str, detail: Value) -> Value {
    json!({"type":"event", "mode":mode, "event":name,
        "receivedAt":stamp.received_at, "monotonicMs":stamp.monotonic_ms, "detail":detail})
}

#[derive(Default)]
struct Stats {
    frames: u64,
    emitted: u64,
    unreadable: u64,
    repeats: u64,
    errors: u64,
    first: Option<Stamp>,
    last: Option<Stamp>,
    first_pts: Option<f64>,
    last_pts: Option<f64>,
    first_identified: Option<Stamp>,
    last_identified: Option<Stamp>,
    last_counter: Option<u32>,
    stalls: u64,
}

impl Stats {
    fn record(&mut self, f: &Frame, dedup: bool) -> bool {
        self.frames += 1;
        if self.first.is_none() {
            self.first = Some(f.stamp);
            self.first_pts = f.pts_time;
        }
        self.last = Some(f.stamp);
        self.last_pts = f.pts_time;
        let repeat = if let Some(b) = f.bands {
            let repeat = self.last_counter == Some(b.counter);
            if !repeat {
                self.first_identified.get_or_insert(f.stamp);
                self.last_identified = Some(f.stamp);
            } else {
                self.repeats += 1;
            }
            self.last_counter = Some(b.counter);
            repeat
        } else {
            self.unreadable += 1;
            false
        };
        let emit = !dedup || (f.bands.is_some() && !repeat);
        self.emitted += u64::from(emit);
        emit
    }

    fn summary(&self, mode: &str, started: Stamp, ended: Stamp, reason: &str) -> Value {
        let span = self
            .first
            .zip(self.last)
            .map(|(a, b)| b.monotonic_ms - a.monotonic_ms);
        let pts_span = self.first_pts.zip(self.last_pts).map(|(a, b)| b - a);
        let unique_span = self
            .first_identified
            .zip(self.last_identified)
            .map(|(a, b)| b.monotonic_ms - a.monotonic_ms);
        let changes = self.frames - self.unreadable - self.repeats;
        json!({
            "type":"summary", "mode":mode, "reason":reason,
            "startedAt":started.received_at, "endedAt":ended.received_at, "durationMs":ended.monotonic_ms,
            "firstFrameAt":self.first.map(|s| s.received_at), "firstFrameMs":self.first.map(|s| s.monotonic_ms),
            "lastFrameAt":self.last.map(|s| s.received_at), "lastFrameMs":self.last.map(|s| s.monotonic_ms),
            "firstIdentifiedMs":self.first_identified.map(|s| s.monotonic_ms),
            "frames":self.frames, "records":self.emitted, "unreadable":self.unreadable,
            "repeats":self.repeats, "counterChanges":changes,
            "sampleSpanMs":span, "ptsSpanSec":pts_span,
            "fps":span.filter(|v| *v > 0.).map(|v| self.frames.saturating_sub(1) as f64 * 1000. / v),
            "wallFps":(mode != "decode-image" && ended.monotonic_ms > 0.).then(|| self.frames as f64 * 1000. / ended.monotonic_ms),
            "ptsFps":pts_span.filter(|v| *v > 0.).map(|v| self.frames.saturating_sub(1) as f64 / v),
            "counterFps":unique_span.filter(|v| *v > 0.).map(|v| changes.saturating_sub(1) as f64 * 1000. / v),
            "errors":self.errors, "stalls":self.stalls,
        })
    }
}

/// The caller owns logging and the deadline, independently of blocking Windows
/// APIs (including URL resolution). The bounded queue holds only small records,
/// not image buffers. A timed-out worker cannot keep the executable alive.
fn run_live(
    out: &mut dyn Write,
    mode: &str,
    start: Instant,
    duration: Duration,
    worker: impl FnOnce(SyncSender<Message>, Instant) -> Result<()> + Send + 'static,
) -> Result<bool> {
    let started = Stamp::now(start);
    let deadline = start + duration;
    let (tx, rx) = mpsc::sync_channel(256);
    let worker = thread::spawn(move || {
        if let Err(e) = worker(tx.clone(), deadline) {
            event(
                &tx,
                start,
                "error",
                json!({"message": format!("{e:#}")}),
                true,
            );
        }
        let _ = tx.send(Message::Done);
    });
    let (stats, reason) = collect(out, mode, start, deadline, &rx)?;
    drop(rx);
    if worker.is_finished() {
        let _ = worker.join();
    }
    line(out, stats.summary(mode, started, Stamp::now(start), reason))?;
    Ok(stats.errors == 0 && stats.frames > 0 && (mode != "window" || stats.emitted > 0))
}

fn collect(
    out: &mut dyn Write,
    mode: &str,
    start: Instant,
    deadline: Instant,
    rx: &Receiver<Message>,
) -> Result<(Stats, &'static str)> {
    let mut stats = Stats::default();
    let mut stalled = false;
    let mut last_size = None;
    let dedup = mode == "window";
    let reason = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break "duration";
        }
        match rx.recv_timeout(remaining.min(Duration::from_millis(50))) {
            Ok(Message::Frame(f)) => {
                if last_size != Some((f.w, f.h)) {
                    line(
                        out,
                        event_record(mode, f.stamp, "format", json!({"w":f.w,"h":f.h})),
                    )?;
                    last_size = Some((f.w, f.h));
                }
                if stats.record(&f, dedup) {
                    if stalled {
                        line(out, event_record(mode, f.stamp, "resume", json!({})))?;
                        stalled = false;
                    }
                    line(out, frame_record(&f, mode))?;
                }
            }
            Ok(Message::Event {
                stamp,
                name,
                detail,
                error,
            }) => {
                stats.errors += u64::from(error);
                line(out, event_record(mode, stamp, name, detail))?;
            }
            Ok(Message::Done) => {
                break if stats.errors > 0 {
                    "error"
                } else {
                    "source-ended"
                };
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                stats.errors += 1;
                break "worker-disconnected";
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        let now = Stamp::now(start);
        let last = if dedup {
            stats.last_identified
        } else {
            stats.last
        };
        let gap = now.monotonic_ms - last.map_or(0., |s| s.monotonic_ms);
        if !stalled && gap > 250. {
            stalled = true;
            stats.stalls += 1;
            line(
                out,
                event_record(
                    mode,
                    now,
                    "stall",
                    json!({"gapMs": gap, "waitingFor": if dedup {"newCounter"} else {"sample"}}),
                ),
            )?;
        }
    };
    Ok((stats, reason))
}

fn decode_image(
    out: &mut dyn Write,
    start: Instant,
    png: PathBuf,
    roi: Option<Roi>,
    auto: bool,
) -> Result<bool> {
    let started = Stamp::now(start);
    let result = read_image(start, png, roi, auto);
    let mut stats = Stats::default();
    let reason = match result {
        Ok(f) => {
            stats.record(&f, false);
            line(out, frame_record(&f, "decode-image"))?;
            "image"
        }
        Err(e) => {
            stats.errors += 1;
            line(
                out,
                event_record(
                    "decode-image",
                    Stamp::now(start),
                    "error",
                    json!({"message": format!("{e:#}")}),
                ),
            )?;
            "error"
        }
    };
    line(
        out,
        stats.summary("decode-image", started, Stamp::now(start), reason),
    )?;
    Ok(stats.frames > 0 && stats.unreadable == 0)
}

fn read_image(start: Instant, png: PathBuf, roi: Option<Roi>, auto: bool) -> Result<Frame> {
    let img = image::open(png)?.to_luma8();
    let (w, h) = img.dimensions();
    let p = Pixels::new(img.as_raw(), w, h, w as i32, 1)?;
    let (roi, bands) = if auto {
        bands::locate(&p, None).map_or((None, None), |(r, b)| (Some(r), Some(b)))
    } else {
        let r = roi.unwrap_or(p.full());
        anyhow::ensure!(p.contains(r), "ROI outside image or too small");
        (Some(r), bands::decode(&p, r))
    };
    Ok(Frame {
        stamp: Stamp::now(start),
        w,
        h,
        pts_time: None,
        bands,
        roi,
    })
}

fn run() -> Result<bool> {
    let cli = Cli::parse();
    anyhow::ensure!(
        cli.duration.is_finite() && cli.duration > 0. && cli.duration <= 86400.,
        "duration must be in (0, 86400] seconds"
    );
    let duration = Duration::from_secs_f64(cli.duration);
    let mut out: Box<dyn Write> = match cli.out {
        Some(path) => Box::new(BufWriter::new(
            File::create(path).context("create output file")?,
        )),
        None => Box::new(io::stdout().lock()),
    };
    let start = Instant::now();
    match cli.command {
        Command::DecodeImage { png, roi, auto } => decode_image(&mut *out, start, png, roi, auto),
        #[cfg(windows)]
        Command::MfRtsp {
            url,
            low_latency,
            buffer_secs,
        } => run_live(
            &mut *out,
            "mf-rtsp",
            start,
            duration,
            move |tx, deadline| mf::run(&url, low_latency, buffer_secs, start, deadline, tx),
        ),
        #[cfg(windows)]
        Command::Window { title, roi } => {
            run_live(&mut *out, "window", start, duration, move |tx, deadline| {
                window::run(&title, roi, start, deadline, tx)
            })
        }
        #[cfg(not(windows))]
        _ => anyhow::bail!("live probes require Windows"),
    }
}

fn main() {
    match run() {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("{e:#}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_records_only_counter_changes() {
        let mut stats = Stats::default();
        for (index, counter) in [Some(1), Some(1), None, Some(1), Some(2), Some(1)]
            .into_iter()
            .enumerate()
        {
            let frame = Frame {
                stamp: Stamp {
                    received_at: index as u64,
                    monotonic_ms: index as f64 * 50.,
                },
                w: 640,
                h: 360,
                pts_time: None,
                roi: None,
                bands: counter.map(|counter| Bands {
                    counter,
                    clock_low32: 0,
                }),
            };
            assert_eq!(
                stats.record(&frame, true),
                [true, false, false, false, true, true][index]
            );
        }
        assert_eq!(stats.frames, 6);
        assert_eq!(stats.repeats, 2);
        assert_eq!(stats.emitted, 3);
        assert_eq!(stats.unreadable, 1);
    }
}
