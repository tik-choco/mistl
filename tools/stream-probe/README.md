# stream-probe

Standalone Windows measurement CLI for the stream lab. This is not part of
the mistl package or workspace and has no dependency on the daemon.

## Build and run

From the repository root (PowerShell):

```powershell
cargo build --release --locked --manifest-path tools/stream-probe/Cargo.toml --target-dir target/stream-probe
cargo test --release --locked --manifest-path tools/stream-probe/Cargo.toml --target-dir target/stream-probe
$probe = './target/stream-probe/release/stream-probe.exe'
& $probe mf-rtsp rtspu://127.0.0.1:8554/stream --duration 10 --out target/stream-probe/udp.jsonl
& $probe mf-rtsp rtspt://127.0.0.1:8554/stream --duration 10
& $probe window --title 'VRChat' --duration 30 --out target/stream-probe/window.jsonl
& $probe window --title 'VRChat' --roi 320,180,1280,720 --duration 30
& $probe decode-image frame.png
& $probe decode-image screenshot.png --roi 320,180,1280,720
& $probe decode-image screenshot.png --auto
```

Always use the separate `--target-dir target/stream-probe` (relative to the
repository root). The existing root `/target` ignore rule covers this directory;
the standalone application has its own checked-in Cargo.lock. Running Cargo
against this manifest without an explicit target directory instead creates an
unignored `tools/stream-probe/target/`.

`--out` and `--duration` may occur before or after the subcommand. Output is
UTF-8 JSONL, flushed per record. The default duration is 10 seconds, measured
from before source opening, not from first-frame arrival. Windows startup/read
calls can block, so the independent logging thread owns the deadline and
always finishes the JSONL summary even if the source worker must be terminated
with the process. A closed window, EOF or fatal error can finish early.
`decode-image` reads one image immediately regardless of duration. Exit 1
indicates an error or no frames (no identified frames for window/image);
RTSP video without identification bands is still a successful decode.

### Sources

- `mf-rtsp`: uses the installed Media Foundation URL source and
  `IMFSourceReader` with decoded NV12 output. No FFmpeg or RTSP reimplementation
  is involved. This measures sample delivery, not display at a presentation
  clock. The network source may buffer and deliver samples in bursts.
- `window`: uses Windows Graphics Capture with the system's native update
  interval through windows-capture 2.0. Match a unique visible top-level
  window title substring (case insensitive); the probe refuses ambiguous
  matches. Use the **full video rectangle** (not just the band strip) for
  `--roi x,y,w,h`, in physical capture-frame pixels, including any window
  decoration. The ROI need not be an exact crop if the two bands' centers are
  still correct. If omitted, the probe attempts to locate a mostly
  front-facing 16:9 or 4:3 pattern using horizontal high/low runs, cell-grid
  spacing, the check byte and a sender clock within five minutes of local
  time. A found ROI is cached and reacquired after repeated failures.
- `decode-image`: defaults to the entire PNG as the video rectangle. Use
  `--roi` to read an embedded image or `--auto` to search without a clock
  freshness assumption.

`src/bands.rs` mirrors [pattern.mjs](../stream-lab/pattern.mjs): the top two
bands each occupy 1/12 of video height, each has 32 LSB-first cells, band zero
contains a 24-bit counter and its XOR check byte, and band one contains the
sender Unix millisecond clock modulo 2^32. Brightness is estimated separately
for the two bands, and five samples around each cell's center vote on the bit.
Unit tests cover the original layout, corrupted check, scaling to 0.4x,
blur, contrast/brightness changes, mild perspective, embedded video, and
clock wraparound. This is not a general perspective rectifier: use a manual
ROI with sufficiently front-facing video; strongly skewed, occluded, tiny,
or severely blurred video may fail. The check byte is only eight bits and
does not protect the clock, so false positives/clock errors remain possible.

## JSONL contract

Each line has `type`: `frame`, `event`, or `summary` and `mode`:
`mf-rtsp`, `window` or `decode-image`.

```json
{"type":"frame","mode":"mf-rtsp","receivedAt":1796183767688,"monotonicMs":5280.1,"ptsTime":0.033,"w":640,"h":368,"counter":null,"clockLow32":null,"latencyMs":null,"roi":null}
```

| Frame field | Meaning |
| --- | --- |
| `receivedAt` | Unix wall time in integer milliseconds at the source callback/sample return (before pixel decoding). Directly compatible with analyze.mjs. |
| `monotonicMs` | Monotonic elapsed milliseconds since probe start. Use for rates and freezes even if the wall clock changes. |
| `ptsTime` | Media Foundation sample timestamp in seconds (100-ns units divided by 10^7); null for image and window. |
| `w`, `h` | Dimensions of the decoded sample or entire captured window, not the ROI. MF may report coded/padded dimensions rather than the display aperture. |
| `counter`, `clockLow32` | Decoded 24-bit frame ID and unsigned wrapping clock, both null on failed check. |
| `latencyMs` | Signed wrapping wall-clock subtraction, equivalent to `receivedAt - expandClock(clockLow32, receivedAt)`. Only meaningful for synchronized clocks within half a wrap; null for unreadable bands or a still image. |
| `roi` | Video rectangle `{x,y,w,h}` in captured pixels, or null (MF uses the full sample). Auto-located ROI is approximate. |

MF emits every decoded sample (including unreadable or repeated counters).
Window mode observes every callback but emits a frame only for a valid counter
different from the last valid counter; repeats and unreadable frames are
counted in the summary, not emitted as frame records. A frame with the same
counter after unreadable captures is still a repeat. Reordered counters count
as changes, not necessarily distinct identities. The analyzer can consume
frame lines directly with its existing `receivedAt,counter,clockLow32,w,h,ptsTime`
fields. Prefer `monotonicMs` for continuity/freezes and `receivedAt` for
latency. Pass the summary's `endedAt` to continuity measurement to include
trailing freezes; window-mode duplicate/unreadable counts must be taken from
the summary. Raw WGC sample count is not video FPS.

Event records have `event`, `receivedAt`, `monotonicMs`, and `detail`.
Events include `opening`, `opened`, `networkTransport` (best-effort MF
network statistics, or an unavailable message), `format`,
`mediaTypeChanged`, `streamTick`, `located`, `windowSelected`,
`windowClosed`, `endOfStream`, `error`, and `sampleError`. A `stall`
indicates over 250 ms since the last sample (MF) or changed counter (window),
including startup; `resume` is emitted on recovery. An event's timestamp
can follow the related frame's timestamp even when the event precedes the
frame in the file.

The last line is a summary containing:

- `reason` (`duration`, `source-ended`, `error`, `worker-disconnected`,
  or `image`), `startedAt`, `endedAt` (Unix ms), `durationMs` (elapsed).
- `firstFrameAt`, `lastFrameAt` (Unix ms), `firstFrameMs`, `lastFrameMs`,
  `firstIdentifiedMs` (elapsed ms, null if absent).
- `frames` (all samples/captures), `records` (emitted frame records),
  `unreadable`, `repeats`, `counterChanges`, `errors`, `stalls`.
- `sampleSpanMs`, `ptsSpanSec` (last minus first timestamps).
- `fps`: (samples - 1) / sample arrival span. A burst produces a very high
  value, unlike a player presentation rate.
- `wallFps`: samples / entire elapsed duration, including startup and stalls.
- `ptsFps`: (samples - 1) / PTS span, if PTS is available.
- `counterFps`: (changed counters - 1) / first-to-last changed counter
  arrival span.

Rates with unavailable/zero denominators are null. No compressed packet
bitrate or per-sample playback/display pacing is measured.

## RTSP support

Microsoft's [supported protocols documentation](https://learn.microsoft.com/en-us/windows/win32/medfound/supported-protocols)
describes the MF network source's RTSP scheme handler: `rtsp://` may roll
over between UDP and TCP (and HTTP); `rtspu://` explicitly selects UDP;
`rtspt://` explicitly selects TCP. The rollover preference depends on Fast
Cache settings. The native source's support for standard H.264 RTP is
version-dependent: [AVPro's supported media notes](https://www.renderheads.com/content/docs/AVProVideo-v3/articles/supportedmedia.html)
describe older RTSP support as limited, with apparent H.264 improvements from
Windows 10 1803. Microsoft documents the H.264 decoder independently of the
RTSP network source, so decoder availability alone does not guarantee RTSP
interoperability.

[AVPro Windows options](https://www.renderheads.com/content/docs/AVProVideo/articles/inline-component-media-player-properties-windows.html)
default to Media Foundation but also offer DirectShow and WinRT. The AVPro
Windows backend can use MF MediaEngine rather than Source Reader, with its
own buffering, hardware decoding and presentation clock. VRChat's specific
backend/settings are not established by this tool. DirectShow with a suitable
RTSP source/filter is another possible implementation, not verified here.

## Reproduce local verification

The existing daemon's `stream selftest --audio aac --seconds 90` serves H.264
with AAC (use a separate dev state directory and instance; see
[stream verification](../../docs/stream-verify.md)). Use the returned port with
both forced URL schemes. The selftest's moving scene is not the stream lab
identity pattern, so null counters are expected; it verifies decoding only.

For WGC, start an interactive PowerShell window fixture:

```powershell
powershell -NoProfile -File tools/stream-probe/test-pattern.ps1 -Seconds 45
```

In a second console:

```powershell
& $probe window --title 'Stream Probe Test Pattern' --roi 120,120,640,360 --duration 10
& $probe window --title 'Stream Probe Test Pattern' --duration 10
```

The borderless fixture has a 960x600 canvas with a 640x360 video rectangle and
advances the counter and wall clock on each repaint. Actual timer/repaint rate
depends on Windows scheduling. Press Escape in the fixture to close it early.
WGC and MF networking should be tested in a normal interactive Windows user
session, not a service or a restricted offline sandbox.

### Verification on Windows 11 (2026-12-02)

Release build and all seven unit tests passed with Rust 1.93.1,
windows 0.62.2 and windows-capture 2.0.0. The already built
`target/lab/mistl.exe` selftest (640x360 at requested 30 fps, AAC)
successfully resolved and delivered native MF H.264 samples for each scheme.
Measured over 10 seconds in an interactive user session:

| URL scheme | MF actual transport | First sample | Samples | Wall FPS | PTS FPS |
| --- | --- | ---: | ---: | ---: | ---: |
| rtspu | UDP | 5.54 s | 127 | 12.70 | 28.64 |
| rtspt | TCP | 5.50 s | 126 | 12.59 | 28.63 |
| rtsp | UDP | 5.44 s | 126 | 12.58 | 28.63 |

The negotiated sample size was 640x368. The samples covered about 4.4 seconds
of media PTS, but arrived in a burst spanning only 67-93 ms, followed by a
stall until the deadline. Each run had zero stream/decode errors, two stall
events (startup and the trailing stall), and no readable identities because
selftest does not draw the bands. These measurements show that the native
MF RTSP source accepts this stream; they do not show 30 fps paced playback.
In the restricted offline account, MF instead failed at URL resolution with
`0x80072EE4` (WinINet internal error); that was not a codec or transport
rejection in the normal Windows user session.

The live WGC fixture was captured for ten seconds each:

| Mode | First capture | Captures | Changed counters | Repeats | Unreadable | Counter FPS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Explicit ROI | 251 ms | 398 | 209 | 188 | 1 | 21.37 |
| Auto ROI | 238 ms | 373 | 209 | 163 | 1 | 21.34 |

Both had zero errors or stalls. Auto-location found an approximate
`120,111,640,360` rectangle vs the actual `120,120,640,360`. The WinForms
fixture repainted at about 21 fps (not a calibrated 30-fps source). All 209
emitted counters were contiguous in each run; the paint-to-callback latency
median was 4 ms, with p95 of 18 ms (explicit ROI) and 21 ms (auto). This is a
local fixture latency, not VRChat end-to-end latency. A generated PNG also
decoded the expected counter `0x123456` and clock `0x89abcdef`.
