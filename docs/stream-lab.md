# Stream lab

The stream lab runs a browser screen share or Windows native screen share
through the real mistl relay and
decodes the relay's output with FFmpeg over both UDP and TCP by default.
On Windows it can also measure Media Foundation (MF) sample delivery and
observe the video displayed in an explicitly selected VRChat window. Use it to compare
builds or encoder settings and check whether initial WebRTC offer order affects
relay lock. The synthetic feed carries a frame counter and sender clock so the
lab can measure startup, unique-frame rate, dropped frames, freezes, and
end-to-end latency. It also records bitrate, decode errors, and resolution
changes and compares video presentation timestamps with elapsed wall time.
[Stream relay findings](stream-findings.md)

## Run

Use a release-optimized mistl build, Node.js 22 or later, Chrome or Edge, and
FFmpeg and FFprobe on PATH. The sender and relay need to reach public Nostr
signaling. Browser mode also needs a mistlib wasm package and the mistlib-web
wrapper; native mode needs a Windows desktop session but no npm packages.
Run from the mistl repository root.

```console
just stream-lab
node tools/stream-lab/run.mjs --order native-first --transport tcp --duration 20 --label native-tcp
just stream-lab --sender native --encoder hardware --w 1920 --h 1080 --fps 30 --duration 30
just stream-lab --sender native --encoder software --w 1280 --h 720 --fps 30 --duration 30
just stream-lab --order browser-first --readers ffmpeg,mf --duration 20
just stream-lab --order browser-first --readers ffmpeg,mf --mf-low-latency --duration 20
```

The default browser run creates a fresh daemon state directory, browser profile, and
random room for each of the two offer orders. It starts both RTSP readers
concurrently after the relay locks onto the test publisher. The lab waits up
to 60 seconds after publication for lock and reports `no_lock` if it times
out. The runner stops its browser and daemon after each scenario.

Native mode starts a second, isolated sharer daemon (`lab-sharer`) and opens the
pattern page as a visible Chrome/Edge app window with a unique title. It
captures only that window with Windows Graphics Capture, not the monitor.
The browser draws the pattern without joining the room or publishing WebRTC.
The sharer publishes H.264 video to the same room as the relay; both RTSP
readers connect to the relay, not to the sharer's local RTSP server. The
daemons have separate state and loopback RTSP ports. Native mode runs one
scenario rather than the two browser offer orders. The requested window size
is an outer size; the runner fits it proportionally inside the display's
available work area, without going fullscreen. DWM can exclude invisible
resize borders, so the decoded resolution can differ slightly from the app
window bounds. Do not minimize or resize the window during a measurement.

Outside the lab, select a capture target for a single command:

```console
mistl stream start --window "Window title substring"
mistl stream share --room <room> --window "Window title substring"
```

This is Windows native capture only. A case-sensitive title substring must
match exactly one capturable window; a missing or ambiguous match is an error.
Omit `--window` to capture the primary monitor as before. Closing a selected
window stops its capture pipeline and any share. Resizing it reconfigures the
encoder for the new dimensions and starts a new keyframe. No capture-target
config key is persisted. The next capture uses the current `stream.encoder`
setting (`auto`, `hardware`, or `software`), including after a window closes.

| Option | Default and usage |
| --- | --- |
| `--bin <path>` | Newest of the `target/lab` and `target/release` binaries (`mistl.exe` on Windows). The just recipe builds the `lab` profile. |
| `--duration <seconds>` | `30` wall-clock seconds per reader after lock. The analyzer sends FFmpeg `q` at the deadline and kills it if it has yet to exit after two more seconds. |
| `--sender browser\|native` | `browser`. Native uses a visible Windows app window and native share. |
| `--encoder auto\|hardware\|software` | `auto`. Native sender's `stream.encoder` in its disposable config; hardware requires an available hardware MFT. |
| `--order browser-first\|native-first\|both` | `both` (browser mode only); viewer mode defaults to `browser-first`. |
| `--transport udp\|tcp\|both` | `both` |
| `--readers ffmpeg,mf` | `ffmpeg`. Select either or both. MF is Windows-only and informational. |
| `--mf-low-latency` | Request MF Source Reader low-latency processing (off by default). |
| `--mf-buffer-secs <seconds>` | Optional network source startup buffering override; `0` disables buffer management. |
| `--viewer vrchat\|lab-pattern` | Off by default. Observe exactly one matching window after manual preparation. `lab-pattern` is reserved for the lab-owned test fixture. |
| `--roi x,y,w,h` | Viewer video rectangle in physical capture-frame pixels. Without it, attempt automatic band location. |
| `--wait-secs <seconds>` | Wait this long after printing the URL instead of prompting for Enter. Required without an interactive terminal. |
| `--w <pixels>` and `--h <pixels>` | `1920` × `1080` |
| `--fps <rate>` | `30` frames per second drawn by the sender |
| `--capture tab\|canvas` | `tab` captures the browser tab through `getDisplayMedia`. Use `canvas` to capture the canvas directly if tab capture fails. |
| `--audio 0\|1` | `1` adds a synthetic audio tone in browser mode; native share is video-only. |
| `--max-bitrate <bps>` | `8000000`. Use `0` to skip applying the encoding parameters. |
| `--max-fps <rate>` | `30` sets the encoder's frame-rate cap |
| `--hint detail\|motion\|text` | Empty by default. Sets the video track's content hint. |
| `--degradation balanced\|maintain-framerate\|maintain-resolution` | Empty by default. Sets the encoder's degradation preference. |
| `--mistlib <pkg dir>` | Override the mistlib WASM package directory |
| `--mistlib-web <dir>` | Override the mistlib-web wrapper directory |
| `--mistlib-tag <tag>` | `beta`. Select the wrapper dist-tag and its declared compatible WASM peer dependency. |
| `--refresh-npm` | Reinstall both published packages when the run uses the npm fallback |
| `--headed` | Show the browser window. Browser mode defaults to headless; native mode is always visible. |
| `--label <name>` | `run`. Used in the default output directory name. |
| `--out <dir>` | `target/stream-lab/<timestamp>-<label>` |
| `--keep` | Preserve temporary daemon state and browser profiles. Paths are recorded in `report.json`. |

### Choose the mistlib packages

The lab resolves each package independently in this order.

1. Pass `--mistlib <pkg dir>` or `--mistlib-web <dir>` for the run.
2. Set `STREAM_LAB_MISTLIB` or `STREAM_LAB_MISTLIB_WEB` to point to a package
   directory.
3. Leave the path unset to use the published packages. The lab uses npm to
   install `@tik-choco/mistlib` and `@tik-choco/mistlib-web` under
   `target/stream-lab/npm/`. The first install needs registry access. Later
   runs reuse the install for the same tag. Use `--refresh-npm` to reinstall
   the current tag or `--mistlib-tag` to select a different tag. The npm
   installer selects the WASM version from the wrapper's published peer
   dependency instead of assuming both packages have compatible dist-tags.

To test an unreleased WASM build, run `wasm-pack build --target web` in the
mistlib WASM crate and set `STREAM_LAB_MISTLIB` to the generated `pkg`
directory. Leave the wrapper path unset to use the published wrapper, or set
`STREAM_LAB_MISTLIB_WEB` to a compatible local wrapper directory.

Set `STREAM_LAB_BROWSER` to a browser executable path to override detection.
If the selected wasm build exports `set_local_track_encoding`, the sender
records whether applying the encoding parameters succeeded.

### MF reader (Windows)

The runner builds the [standalone probe](../tools/stream-probe/README.md) into
`target/stream-probe/release/` using its locked manifest if the executable
is missing. Rebuild explicitly after editing the probe. It launches the
selected readers concurrently at publisher lock, with `rtspu://` for UDP
and `rtspt://` for TCP. MF uses the installed Windows network source and
decoder, not FFmpeg. Compare its default behavior with
`--mf-low-latency` (pipeline attribute) or `--mf-buffer-secs 0` (network
source property) separately. These options do not configure AVPro or VRChat.

### VRChat window observation (Windows, interactive)

```console
just stream-lab --viewer vrchat --readers ffmpeg,mf --duration 30
just stream-lab --viewer vrchat --sender native --encoder hardware --roi 320,180,1280,720 --wait-secs 20
```

1. Start VRChat yourself and enter a world with a compatible video player.
   Start the lab. It starts the isolated relay and synthetic sender and
   prints the loopback RTSP URLs after publisher lock.
2. Paste one of those URLs into the in-world video player yourself. Keep
   the synthetic video front-facing, unobscured and large enough to read
   both bands. Press Enter in the terminal once the video is visible, or
   use `--wait-secs` to allow time for manual preparation.
3. The lab then invokes `stream-probe window --title VRChat` for the
   selected duration. It never opens, controls or sends input to VRChat,
   and never captures a monitor. Missing or ambiguous window matches are
   errors. The sender remains running until both the automatic readers
   and the viewer observation finish. Automatic readers start at lock,
   independently of how long manual preparation takes.

The ROI is the full video rectangle in physical window capture pixels, not
the bands alone. It can be supplied if automatic location cannot read the
pattern. A failed band check is counted as unreadable; repeated counters
are not new displayed frames. The latency is from the sender clock to the
window callback on the same machine, including player/display buffering.
The reader-start time is after the manual wait, not the player's startup.
Only observe the lab's pattern. Do not select unrelated desktop content.

To exercise the viewer plumbing without VRChat, run the lab's
`tools/stream-probe/test-pattern.ps1` fixture in a separate console (or play
the lab RTSP URL in a window titled `Stream Probe Test Pattern`), then use
`--viewer lab-pattern --roi 120,120,640,360 --wait-secs 10` for the fixture.
The fixture draws its own clock, so its latency does not measure RTSP
playback. Use a sufficiently long fixture duration to cover relay startup
and the observation. See [probe instructions](../tools/stream-probe/README.md).

## Read the report

- `summary.md` has one row per scenario and RTSP transport. The runner also
  prints this table. The observed order comes from the first daemon
  `IceState` signaling line for that browser peer. `HaveRemoteOffer` means
  browser-first and `HaveLocalOffer` means native-first. The table includes the
  steady-state wall span, first decoded PTS, clock rate, and jump count.
  For native mode, offer order is not applicable. The extra capture table
  shows the requested and active encoder, decoded resolution, capture
  throughput, per-stage mean times, and drop-reason counts.
- `report.json` includes parameters, build, browser, and mistlib package versions, publisher
  lock, once-per-second stream status, browser WebRTC stats, and per-transport
  metrics. `startupMs` runs from browser publication to the first decoded
  frame. If the counter first jumps past a missing value within one second
  of decoding, `startup.staleFrames` counts the decoded frames before the
  jump and `startup.jumpFrames` counts the skipped counters at the jump.
  Both counts are zero when there is no startup jump. The landing frame
  starts the steady-state FPS, continuity, and latency measurements.
  `wallSpanMs` runs from the first steady-state frame received to the last.
  FPS divides the number of unique-frame intervals by that span. Freeze timing
  ends at the last received frame. Bitrate counts compressed video packet bytes
  observed through FFmpeg's packet output during the same receive window.
  `senderSkips` counts single missing counters when the time between identified
  frames is less than 1.5 frame intervals at the requested `--fps`.
  `gaps.missingFrames` counts missing counters when the interval is at least
  1.5 frame intervals or the jump skips multiple counters.
  `mediaClock.firstPts` records the first decoded presentation timestamp in
  seconds, including startup. `ptsSpanSec` and `wallSpanSec` cover the
  steady-state endpoints. `rate` divides the PTS span by the wall span and is
  unavailable if the wall span is zero or either endpoint lacks a PTS.
  `jumps` counts backwards PTS changes and forward changes larger than three
  frame intervals at the requested FPS. `maxJumpSec` is the largest absolute
  flagged change, or zero if there were none. Drift and jumps can affect players
  such as AVPro that pace playback by presentation timestamps.
  Latency runs from drawing a frame in the browser to receiving its decoded
  bytes with FFmpeg's low-latency input settings. It includes FFmpeg decode
  and pipe time and is intended for comparing builds. Compare browser outbound
  resolution, target bitrate, quality-limitation reason, and available outgoing
  bitrate with the receiver metrics to investigate encoder adaptation.
- Native runs include the actual app bounds and viewport in `window`,
  the sharer's status, encoder, and `nativeCapture.samples` (periodic
  `native capture summary` log entries) in `report.json`.
  `nativeCapture.totals` aggregates all complete capture intervals,
  including room-lock time: encoded frames divided by elapsed interval
  seconds, means weighted by stage sample counts, maxima, and sums of
  individual drop reasons. `paced_or_invalid` includes intentional
  pacing; `share_dropped` is separate from local capture drops.
  `decodedFps` counts all decoded frame intervals, while `fps` counts unique
  identified frames. The analyzer accounts for non-client window chrome
  when decoding the identity bands. Native startup includes the share
  command and room join; the browser publishes no media in this mode.
- Each scenario directory contains `daemon.log` (and `sharer.log` for native mode). Its transport directories
  contain `ffmpeg.stderr.log` and `frames.csv` when the reader produced them.
  The CSV contains receive times, frame counters, sender-clock values, and
  decoded frame dimensions, and `ptsTime` in seconds from FFmpeg's `showinfo`.
- When MF or a viewer is selected, the reader comparison table shows first
  sample/identified-frame time relative to reader start, arrival-span identity
  and sample FPS, full wall-duration FPS (including startup and stalls),
  unreadable count, freezes and latency. MF/window freezes include a trailing
  stall up to the probe's summary deadline; FFmpeg retains its existing
  observed-span continuity metric. MF's sample FPS is not player presentation
  FPS. A buffered burst can produce high arrival-span rates and PTS drift
  despite low wall FPS. MF timings use a monotonic clock for intervals and
  wall time for identity latency. Window observations count unique changing
  identities, and their sample counts/rates describe WGC callbacks, not
  presented frames. Window rows have no PTS or compressed bitrate.
  MF jobs are stored under `mf-udp/` and `mf-tcp/`, and the viewer under
  `viewer/`, with `probe.jsonl` and `probe.stderr.log`. Report entries use
  the corresponding keys in `scenario.transports`; the probe summary and
  events are retained, including errors and nonzero probe exit status.

## Pass thresholds

The run exits with code 1 if any scenario or FFmpeg transport fails. MF and
viewer metrics are informational (including failed probes); they do not gate
the run. If only MF is selected, a pass means the scenario itself succeeded,
not that MF playback met the thresholds. Every scenario
must lock onto its publisher. Browser scenarios must also confirm the
requested offer order; native scenarios must report an active capture encoder.

| Metric | Default | Override |
| --- | --- | --- |
| Startup | ≤ 10,000 ms | `--max-startup-ms` |
| Unique-frame rate | ≥ 80% of requested `--fps` | `--min-fps-ratio` |
| Freeze events | 0 events with a gap over 250 ms | `--max-freezes` |
| Missing counters in steady-state gaps | ≤ 1% of steady-state unique frames | `--max-missing-ratio` |
| Decode errors | 0 | `--max-decode-errors` |
| Resolution changes | ≤ 2 | `--max-resolution-changes` |
| Media clock drift | `rate` within 0.05 of 1.0 | `--max-media-clock-drift` |
| Media clock jumps | 0 | `--max-media-clock-jumps` |

The initial PTS is informational. The drift and jump thresholds apply to the
steady-state timestamps, and an unavailable rate fails the drift threshold.

Use decimals for the ratio overrides, such as `--min-fps-ratio 0.9` or
`--max-missing-ratio 0.02`.

## Limits

MF sample delivery does not establish AVPro playback quality. Use the
semi-automatic viewer observation and the
[manual stream verification guide](stream-verify.md) for in-world checks.
The lab measures video continuity and uses a synthetic scene. The tone
exercises the audio track, while the report's frame metrics describe video.
Public Nostr reachability and relay responsiveness can affect room join and
publisher lock.
