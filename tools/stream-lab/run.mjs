import childProcess, { execFile, fork, spawn } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { addAbortListener, once } from 'node:events';
import { closeSync, existsSync, openSync, statSync } from 'node:fs';
import { mkdir, mkdtemp, readFile, realpath, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { syncBuiltinESMExports } from 'node:module';
import { tmpdir } from 'node:os';
import { dirname, extname, isAbsolute, join, relative, resolve, sep } from 'node:path';
import { createInterface } from 'node:readline/promises';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { parseArgs, promisify } from 'node:util';

const windows = process.platform === 'win32';
const script = fileURLToPath(import.meta.url);
const labDir = fileURLToPath(new URL('.', import.meta.url));
const repoDir = resolve(labDir, '../..');
const npmDir = join(repoDir, 'target', 'stream-lab', 'npm');
const probeTarget = join(repoDir, 'target', 'stream-probe');
const probeBin = join(probeTarget, 'release', 'stream-probe.exe');
const viewerTitles = { vrchat: 'VRChat', 'lab-pattern': 'Stream Probe Test Pattern' };
const defaultMistlibTag = 'beta';
const exec = promisify(execFile);
const lockTimeoutMs = 60_000;
const signaling = { 'browser-first': 'HaveRemoteOffer', 'native-first': 'HaveLocalOffer' };

export const defaultThresholds = Object.freeze({
  maxStartupMs: 10_000,
  minFpsRatio: 0.8,
  maxFreezes: 0,
  maxMissingRatio: 0.01,
  maxDecodeErrors: 0,
  maxResolutionChanges: 2,
  maxMediaClockDrift: 0.05,
  maxMediaClockJumps: 0,
});

const thresholdFlags = {
  'max-startup-ms': 'maxStartupMs',
  'min-fps-ratio': 'minFpsRatio',
  'max-freezes': 'maxFreezes',
  'max-missing-ratio': 'maxMissingRatio',
  'max-decode-errors': 'maxDecodeErrors',
  'max-resolution-changes': 'maxResolutionChanges',
  'max-media-clock-drift': 'maxMediaClockDrift',
  'max-media-clock-jumps': 'maxMediaClockJumps',
};
const pageFlags = {
  w: 'w', h: 'h', fps: 'fps', capture: 'capture', audio: 'audio',
  'max-bitrate': 'maxBitrate', 'max-fps': 'maxFps', hint: 'hint', degradation: 'degradation',
};

const usage = `Usage: node tools/stream-lab/run.mjs [options]

  --bin <exe>                         default: newest lab/release binary
  --duration <seconds>                default: 30
  --sender browser|native             default: browser
  --encoder auto|hardware|software   native sender only; default: auto
  --order browser-first|native-first|both
  --transport udp|tcp|both            both order and transport default to both
  --readers ffmpeg,mf                 default: ffmpeg; MF rows informational
  --mf-low-latency                    set MF_LOW_LATENCY on the Source Reader
  --mf-buffer-secs <seconds>          override network source startup buffer
  --viewer vrchat|lab-pattern         opt-in window observation (Windows only)
  --roi x,y,w,h                       full video rectangle in captured pixels
  --wait-secs <seconds>                wait after printing URLs instead of prompt
  --w <pixels> --h <pixels> --fps <rate>
  --capture tab|canvas --audio 0|1
  --max-bitrate <bps> --max-fps <rate>
  --hint detail|motion|text
  --degradation balanced|maintain-framerate|maintain-resolution
  --mistlib <pkg dir> --mistlib-web <dir>
  --mistlib-tag <tag>                 default: beta
  --refresh-npm                      reinstall the published packages
  --headed --label <name> --out <dir> --keep

Package paths use flags, STREAM_LAB_MISTLIB / STREAM_LAB_MISTLIB_WEB, then npm.

Threshold overrides:
  --max-startup-ms --min-fps-ratio --max-freezes --max-missing-ratio
  --max-decode-errors --max-resolution-changes
  --max-media-clock-drift --max-media-clock-jumps
`;

/** Newest of the `lab` and `release` profile binaries (lab preferred on ties). */
function defaultBin(repoDir, windows) {
  const exe = windows ? 'mistl.exe' : 'mistl';
  const candidates = ['lab', 'release'].map(profile => join(repoDir, 'target', profile, exe)).filter(existsSync);
  if (!candidates.length) return join(repoDir, 'target', 'lab', exe);
  return candidates.reduce((best, bin) => (statSync(bin).mtimeMs > statSync(best).mtimeMs ? bin : best));
}

function numberOption(flag, value, { min = 0, integer = false, max = Infinity } = {}) {
  const number = Number(value);
  if (String(value).trim() === '' || !Number.isFinite(number) || number < min
      || number > max || (integer && !Number.isSafeInteger(number))) {
    throw new Error(`Invalid --${flag}: ${value}`);
  }
  return number;
}

function choice(flag, value, choices) {
  if (!choices.includes(value)) throw new Error(`--${flag} must be one of ${choices.join(', ')}`);
  return value;
}

export function parseOptions(args, now = new Date()) {
  const strings = [
    'bin', 'duration', 'sender', 'encoder', 'order', 'transport', 'readers', 'mf-buffer-secs',
    'viewer', 'roi', 'wait-secs', 'mistlib', 'mistlib-web', 'mistlib-tag', 'label', 'out',
    ...Object.keys(pageFlags), ...Object.keys(thresholdFlags),
  ];
  const { values } = parseArgs({
    args,
    options: {
      ...Object.fromEntries(strings.map(flag => [flag, { type: 'string' }])),
      headed: { type: 'boolean' },
      keep: { type: 'boolean' },
      'refresh-npm': { type: 'boolean' },
      'mf-low-latency': { type: 'boolean' },
      help: { type: 'boolean', short: 'h' },
    },
  });
  if (values.help) return null;

  const label = values.label ?? 'run';
  const stamp = now.toISOString().replaceAll(':', '-');
  const page = {
    w: 1920, h: 1080, fps: 30, capture: 'tab', audio: 1, maxBitrate: 8_000_000,
    maxFps: 30, hint: '', degradation: '',
  };
  for (const [flag, key] of Object.entries(pageFlags)) {
    if (values[flag] !== undefined) page[key] = values[flag];
  }
  for (const key of ['w', 'h', 'fps', 'maxFps']) {
    const flag = key === 'maxFps' ? 'max-fps' : key;
    page[key] = numberOption(flag, page[key], { min: 1, integer: key === 'w' || key === 'h' });
  }
  page.audio = numberOption('audio', page.audio, { max: 1, integer: true });
  page.maxBitrate = numberOption('max-bitrate', page.maxBitrate, { integer: true });
  const sender = choice('sender', values.sender ?? 'browser', ['browser', 'native']);
  const readers = [...new Set((values.readers ?? 'ffmpeg').split(',').map(v => choice('readers', v, ['ffmpeg', 'mf'])))];
  const viewer = values.viewer === undefined ? null : choice('viewer', values.viewer, Object.keys(viewerTitles));
  if (!viewer && (values.roi !== undefined || values['wait-secs'] !== undefined)) {
    throw new Error('--roi and --wait-secs require --viewer');
  }
  if (values.roi !== undefined) {
    const parts = values.roi.split(',');
    if (parts.length !== 4 || !parts.every((v, i) => /^\d+$/.test(v) && Number(v) <= 0xffffffff && (i < 2 || Number(v) > 0))) {
      throw new Error('--roi must be x,y,w,h with nonnegative coordinates and positive dimensions');
    }
  }
  if (!readers.includes('mf') && (values['mf-low-latency'] || values['mf-buffer-secs'] !== undefined)) {
    throw new Error('MF options require --readers mf or ffmpeg,mf');
  }
  if (sender === 'native' && !Number.isInteger(page.fps)) throw new Error('Native --fps must be an integer');
  choice('capture', page.capture, ['tab', 'canvas']);
  choice('hint', page.hint, ['', 'detail', 'motion', 'text']);
  choice('degradation', page.degradation, ['', 'balanced', 'maintain-framerate', 'maintain-resolution']);

  const thresholds = { ...defaultThresholds };
  for (const [flag, key] of Object.entries(thresholdFlags)) {
    if (values[flag] !== undefined) {
      thresholds[key] = numberOption(flag, values[flag], {
        integer: ['maxFreezes', 'maxDecodeErrors', 'maxResolutionChanges', 'maxMediaClockJumps'].includes(key),
      });
    }
  }
  return {
    // `just stream-lab` builds the fast-rebuilding `lab` profile first.
    bin: resolve(values.bin ?? defaultBin(repoDir, windows)),
    durationMs: numberOption('duration', values.duration ?? 30, { min: 0.001 }) * 1000,
    sender,
    encoder: choice('encoder', values.encoder ?? 'auto', ['auto', 'hardware', 'software']),
    order: choice('order', values.order ?? (viewer ? 'browser-first' : 'both'), [...Object.keys(signaling), 'both']),
    transport: choice('transport', values.transport ?? 'both', ['udp', 'tcp', 'both']),
    readers,
    mfLowLatency: values['mf-low-latency'] ?? false,
    mfBufferSecs: values['mf-buffer-secs'] === undefined ? null
      : numberOption('mf-buffer-secs', values['mf-buffer-secs'], { integer: true, max: 0x7fffffff }),
    viewer,
    roi: values.roi,
    waitSecs: values['wait-secs'] === undefined ? null : numberOption('wait-secs', values['wait-secs']),
    mistlib: values.mistlib,
    mistlibWeb: values['mistlib-web'],
    mistlibTag: values['mistlib-tag'] ?? defaultMistlibTag,
    refreshNpm: values['refresh-npm'] ?? false,
    headed: values.headed ?? false,
    label,
    out: resolve(values.out ?? join(repoDir, 'target', 'stream-lab', `${stamp}-${label.replace(/[^\w.-]/g, '_')}`)),
    keep: values.keep ?? false,
    page,
    thresholds,
  };
}

export function selectMistlibPaths(options, env, cwd) {
  const mistlib = options.mistlib ?? (env.STREAM_LAB_MISTLIB || undefined);
  const mistlibWeb = options.mistlibWeb ?? (env.STREAM_LAB_MISTLIB_WEB || undefined);
  return {
    mistlib: mistlib === undefined ? undefined : resolve(cwd, mistlib),
    mistlibWeb: mistlibWeb === undefined ? undefined : resolve(cwd, mistlibWeb),
  };
}

export async function resolveMistlibPackages(options = {}, env = process.env, signal) {
  const selected = selectMistlibPaths(options, env, process.cwd());
  if (selected.mistlib && selected.mistlibWeb) return selected;

  const scope = join(npmDir, 'node_modules', '@tik-choco');
  const installed = { mistlib: join(scope, 'mistlib'), mistlibWeb: join(scope, 'mistlib-web') };
  const tag = options.mistlibTag ?? defaultMistlibTag;
  const tagFile = join(npmDir, 'mistlib-tag');
  const manifests = Object.values(installed).map(path => join(path, 'package.json'));
  if (options.refreshNpm || await readOptional(tagFile) !== `${tag}\n` || !manifests.every(existsSync)) {
    await mkdir(npmDir, { recursive: true });
    await rm(tagFile, { force: true });
    // Windows cannot run npm.cmd directly without a shell.
    const npmCli = join(dirname(process.execPath), 'node_modules', 'npm', 'bin', 'npm-cli.js');
    const npm = args => exec(windows ? process.execPath : 'npm', windows ? [npmCli, ...args] : args,
      { windowsHide: true, signal });
    console.error(`stream-lab: installing mistlib packages with npm tag ${tag}`);
    try {
      // The two dist-tags do not necessarily move together. Honor the
      // wrapper's published WASM peer dependency instead of forcing npm
      // past an incompatible pair.
      const { stdout } = await npm(['view', `@tik-choco/mistlib-web@${tag}`, 'peerDependencies', '--json']);
      const peer = JSON.parse(stdout.trim() || '{}')['@tik-choco/mistlib'] ?? tag;
      await npm(['install', '--no-save', '--no-audit', '--no-fund', '--prefix', npmDir,
        `@tik-choco/mistlib@${peer}`, `@tik-choco/mistlib-web@${tag}`]);
    } catch (error) {
      signal?.throwIfAborted();
      throw new Error(`npm install failed: ${error.stderr?.trim() || error.message}`, { cause: error });
    }
    await readVersions(installed);
    await writeFile(tagFile, `${tag}\n`);
  }

  return {
    mistlib: selected.mistlib ?? installed.mistlib,
    mistlibWeb: selected.mistlibWeb ?? installed.mistlibWeb,
  };
}

export function browserNodeId(order) {
  // The lower ID offers first. See .mistlib-src/mistlib-native/src/transports/webrtc/signaling.rs:1135
  // and .mistlib-src/mistlib-core/src/signaling/courtesy.rs:82.
  const prefix = order === 'browser-first' ? '00000000' : 'ffffffff';
  return prefix + randomUUID().slice(8);
}

export function firstSignalingState(log, nodeId) {
  const peer = `[IceState] peer=${nodeId} `;
  for (const line of log.split(/\r?\n/)) {
    if (!line.includes(peer)) continue;
    const state = line.match(/\bkind=signaling state=(\w+)/);
    if (state) return state[1];
  }
  return null;
}

const dropFields = ['frames_arrived', 'frames_encoded', 'frames_dropped', 'paced_or_invalid',
  'mailbox_replaced', 'encoder_skipped', 'forward_full', 'share_dropped'];

export function parseNativeCapture(log, activeEncoder) {
  const samples = [];
  for (const line of log.replace(/\x1b\[[0-9;]*m/g, '').split(/\r?\n/)) {
    if (!line.includes('native capture summary')) continue;
    const encoder = line.match(/\bencoder=(.*?)\s+\w+=/)?.[1]?.replace(/^"|"$/g, '');
    const sample = { encoder };
    for (const [, key, value] of line.matchAll(/\b(\w+)=([\d.]+(?:e[-+]?\d+)?)(?=\s|$)/gi)) sample[key] = Number(value);
    if (sample.interval_secs > 0) samples.push(sample);
  }
  const totals = {};
  if (samples.length) {
    for (const field of [...dropFields, 'interval_secs']) {
      totals[field] = samples.reduce((sum, sample) => sum + (sample[field] ?? 0), 0);
    }
    totals.achieved_fps = totals.frames_encoded / totals.interval_secs;
    for (const stage of ['map', 'convert', 'encode']) {
      const count = samples.reduce((sum, sample) => sum + (sample[`${stage}_count`] ?? 0), 0);
      const time = samples.reduce((sum, sample) => sum + (sample[`${stage}_count`] ?? 0) * (sample[`${stage}_avg_ms`] ?? 0), 0);
      totals[`${stage}_avg_ms`] = count ? time / count : null;
      totals[`${stage}_max_ms`] = Math.max(...samples.map(sample => sample[`${stage}_max_ms`] ?? 0));
    }
  }
  return { encoder: activeEncoder ?? samples.at(-1)?.encoder ?? null, samples, totals };
}

function transportFailures(scenario, result, fps, thresholds) {
  const failures = [];
  if (scenario.status !== 'ok') failures.push(scenario.status);
  if (!scenario.locked) failures.push('publisher lock');
  if (scenario.order !== 'native' && scenario.observedSignalingState !== signaling[scenario.order]) failures.push('offer order');
  if (scenario.order === 'native' && !scenario.nativeCapture?.encoder) failures.push('encoder status');
  if (result?.error) failures.push('analyzer error');
  const metrics = result?.metrics;
  if (!metrics) return [...failures, 'no metrics'];

  const { maxMediaClockDrift, maxMediaClockJumps } = thresholds;
  const limits = [
    ['startup', metrics.startupMs, value => value <= thresholds.maxStartupMs],
    ['fps', metrics.fps, value => value >= thresholds.minFpsRatio * fps],
    ['freezes', metrics.freezes.events, value => value <= thresholds.maxFreezes],
    ['missing frames', metrics.gaps.missingFrames, value => value <= thresholds.maxMissingRatio * metrics.uniqueFrames],
    ['decode errors', metrics.decodeErrors.count, value => value <= thresholds.maxDecodeErrors],
    ['resolution changes', metrics.resolution.changes, value => value <= thresholds.maxResolutionChanges],
    ['media clock drift', metrics.mediaClock?.rate,
      value => value >= 1 - maxMediaClockDrift && value <= 1 + maxMediaClockDrift],
    ['media clock jumps', metrics.mediaClock?.jumps, value => value <= maxMediaClockJumps],
  ];
  for (const [label, value, withinLimit] of limits) {
    if (!Number.isFinite(value) || !withinLimit(value)) failures.push(label);
  }
  return failures;
}

export function summarize(report) {
  const { scenarios, params } = report;
  const native = params.sender === 'native';
  const transports = params.transport === 'both' ? ['udp', 'tcp'] : [params.transport];
  const cell = (value, digits = 2) => Number.isFinite(value) ? String(Number(value.toFixed(digits))) : '—';
  const lines = [
    '# Stream lab', '',
    `| Scenario | Transport | Observed offer | Lock | Startup (ms) | Startup stale / jump frames | FPS | ${native ? 'Decoded FPS | ' : ''}Decoded | Unique | Missing | Sender skips | Freezes | Resolution changes | Kbps | Decode errors | Latency p50 / p95 (ms) | Wall span (ms) | PTS start (s) / rate / jumps | Result |`,
    `| --- | --- | --- | --- | ---: | ---: | ---: | ${native ? '---: | ' : ''}---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |`,
  ];
  let passed = scenarios.length > 0;
  const readers = params.readers ?? ['ffmpeg'];
  for (const scenario of scenarios) {
    if (scenario.status !== 'ok' || !scenario.locked
        || (scenario.order !== 'native' && scenario.observedSignalingState !== signaling[scenario.order])
        || (scenario.order === 'native' && !scenario.nativeCapture?.encoder)) passed = false;
    for (const transport of transports) {
      if (!readers.includes('ffmpeg')) continue;
      const result = scenario.transports[transport];
      const metrics = result?.metrics;
      const failures = transportFailures(scenario, result, params.page.fps, params.thresholds);
      if (failures.length) passed = false;
      const latency = metrics?.latencyMs;
      const clock = metrics?.mediaClock;
      const row = [
        scenario.order, transport, scenario.observedOrder ?? '—', scenario.locked ? 'yes' : 'no',
        cell(metrics?.startupMs), `${cell(metrics?.startup?.staleFrames)} / ${cell(metrics?.startup?.jumpFrames)}`,
        cell(metrics?.fps), ...(native ? [cell(metrics?.decodedFps)] : []), cell(metrics?.framesDecoded), cell(metrics?.uniqueFrames),
        cell(metrics?.gaps.missingFrames), cell(metrics?.senderSkips), cell(metrics?.freezes.events),
        cell(metrics?.resolution.changes),
        cell(metrics?.bitrateKbps.mean), cell(metrics?.decodeErrors.count), `${cell(latency?.p50)} / ${cell(latency?.p95)}`,
        cell(metrics?.wallSpanMs), `${cell(clock?.firstPts, 3)} / ${cell(clock?.rate, 3)} / ${cell(clock?.jumps)}`,
        failures.length ? `FAIL (${failures.join(', ')})` : 'PASS',
      ];
      lines.push(`| ${row.join(' | ')} |`);
    }
  }
  if (readers.includes('mf') || params.viewer) {
    lines.push('', '### Reader comparison (MF and window observations are informational)', '',
      '| Scenario | Reader | Transport | From publish (ms) | First sample / identity (ms from reader start) | Arrival-span identity / sample FPS | Wall identity FPS | Wall sample FPS | Samples / unreadable | Freezes (after first frame) | PTS rate / jumps | Latency p50 / p95 (ms) | Result |',
      '| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |');
    for (const scenario of scenarios) {
      const jobs = readers.flatMap(reader => transports.map(transport => ({
        reader, transport, key: reader === 'ffmpeg' ? transport : `mf-${transport}`,
      })));
      if (params.viewer) jobs.push({
        reader: params.viewer === 'vrchat' ? 'VRChat window' : 'Lab pattern window (local fixture)',
        transport: 'manual', key: 'viewer',
      });
      for (const { reader, transport, key } of jobs) {
        const result = scenario.transports[key];
        const m = result?.metrics;
        const info = reader !== 'ffmpeg';
        const failures = transportFailures(scenario, result, params.page.fps, params.thresholds);
        if (info && m?.probeExit !== 0 && m) failures.push('probe exit');
        const resultText = info ? `INFO${failures.length && key !== 'viewer' ? ` (${failures.join(', ')})` : ''}`
          : failures.length ? `FAIL (${failures.join(', ')})` : 'PASS';
        const viewerFailed = key === 'viewer' && (!m || m.probeExit !== 0);
        const row = [
          scenario.order, reader, transport, cell(key === 'viewer' ? null : m?.startupMs),
          `${cell(m?.firstSampleMs)} / ${cell(m?.firstIdentifiedMs)}`,
          `${cell(m?.fps)} / ${cell(m?.decodedFps)}`, cell(m?.wallFps), cell(m?.sampleWallFps),
          `${cell(m?.framesDecoded)} / ${cell(m?.unidentifiedFrames)}`,
          cell(m?.freezes?.events),
          `${cell(m?.mediaClock?.rate, 3)} / ${cell(m?.mediaClock?.firstPts == null ? null : m.mediaClock.jumps)}`,
          `${cell(m?.latencyMs?.p50)} / ${cell(m?.latencyMs?.p95)}`,
          viewerFailed ? 'INFO (no usable window observation)' : resultText,
        ];
        lines.push(`| ${row.join(' | ')} |`);
      }
    }
    lines.push('', 'Wall FPS includes startup and stalls; arrival-span FPS can be inflated by bursts. Window samples are WGC callbacks, not presented video frames.');
  }
  if (report.error) passed = false;
  if (native) {
    lines.push('', '### Native capture', '',
      '| Requested encoder | Active encoder | Requested / actual window | Decoded resolution (reader) | Achieved FPS | Map / convert / encode avg (ms) | Paced/invalid | Mailbox replaced | Encoder skipped | Forward full | Share dropped |',
      '| --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |');
    for (const scenario of scenarios) {
      const capture = scenario.nativeCapture;
      const totals = capture?.totals;
      const sizes = [...new Set(Object.values(scenario.transports).flatMap(result =>
        Object.keys(result.metrics?.resolution.distribution ?? {})))].join(', ');
      const bounds = scenario.window;
      lines.push(`| ${params.encoder} | ${capture?.encoder ?? '—'} | ${params.page.w}x${params.page.h} / ${bounds ? `${bounds.outerWidth}x${bounds.outerHeight}` : '—'} | ${sizes || '—'} | ${cell(totals?.achieved_fps)} | ${cell(totals?.map_avg_ms)} / ${cell(totals?.convert_avg_ms)} / ${cell(totals?.encode_avg_ms)} | ${cell(totals?.paced_or_invalid)} | ${cell(totals?.mailbox_replaced)} | ${cell(totals?.encoder_skipped)} | ${cell(totals?.forward_full)} | ${cell(totals?.share_dropped)} |`);
    }
  }
  return { passed, markdown: [...lines, '', `Overall: **${passed ? 'PASS' : 'FAIL'}**`, ''].join('\n') };
}

function childState(child) {
  const done = new Promise(resolve => {
    child.once('error', error => resolve({ error }));
    child.once('exit', (code, signal) => resolve({ code, signal }));
  });
  return { child, done };
}

async function killTree(pid) {
  if (!pid) return;
  try {
    if (windows) await exec('taskkill.exe', ['/PID', String(pid), '/T', '/F'], { windowsHide: true, timeout: 5000 });
    else process.kill(-pid, 'SIGKILL');
  } catch (error) {
    if (processExists(pid)) throw error;
  }
}

function processExists(pid) {
  if (!pid) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    if (error.code === 'ESRCH') return false;
    throw error;
  }
}

async function waitUntil(check, timeoutMs, signal, intervalMs = 250) {
  const deadline = performance.now() + timeoutMs;
  do {
    signal?.throwIfAborted();
    const value = await check();
    if (value) return value;
    const remaining = deadline - performance.now();
    if (remaining <= 0) return null;
    await delay(Math.min(remaining, intervalMs), undefined, { signal });
  } while (performance.now() < deadline);
  return null;
}

function withAbort(promise, signal) {
  let listener;
  const interrupted = new Promise((_, reject) => {
    listener = addAbortListener(signal, () => reject(signal.reason));
  });
  return Promise.race([promise, interrupted]).finally(() => listener[Symbol.dispose]());
}

export function createDaemon(bin, stateDir, outDir, instance = 'lab', logName = 'daemon.log') {
  const args = ['--state-dir', stateDir, '--instance', instance, '--no-tray'];
  const logPath = join(outDir, logName);
  const foregroundLog = join(stateDir, 'foreground.log');
  let foreground;
  let stateLog;
  let activePid;
  let enabling = false;

  async function invoke(command, { timeout = 5000, signal } = {}) {
    const { stdout } = await exec(bin, [...args, ...command], { windowsHide: true, timeout, signal }).catch(error => {
      signal?.throwIfAborted();
      const detail = error.killed ? `timed out after ${timeout / 1000}s`
        : error.stderr?.trim().split(/\r?\n/).findLast(line => line.startsWith('error: '))
          ?? error.message.split('\n')[0];
      throw new Error(`mistl ${command.slice(0, 2).join(' ')}: ${detail}`, { cause: error });
    });
    // The relay command prints its JSON first, followed by VRChat instructions.
    const jsonEnd = stdout.indexOf('\n}');
    return JSON.parse(jsonEnd === -1 ? stdout : stdout.slice(0, jsonEnd + 2));
  }

  const cli = (...command) => invoke(command);

  async function status() {
    // daemon.status never auto-starts; the other CLI commands can.
    return cli('daemon', 'status').catch(() => null);
  }

  return {
    cli,
    // mistl's own IPC timeout for joining a room is 30 seconds.
    relay: (room, signal) => invoke(['stream', 'relay', '--room', room], { timeout: 35_000, signal }),
    share: (room, title, signal) => invoke(['stream', 'share', '--room', room, '--window', title], { timeout: 35_000, signal }),
    async start(signal) {
      const build = await cli('build-info');
      stateLog = join(stateDir, build.channel, instance, 'data', 'daemon.log');
      signal.throwIfAborted();
      const log = openSync(foregroundLog, 'w', 0o600);
      try {
        foreground = childState(spawn(bin, [...args, 'daemon', 'run'], {
          env: { ...process.env, RUST_LOG: 'info,mistl::stream=debug,mistlib_native::transports::webrtc::peer=debug' },
          stdio: ['ignore', 'ignore', log],
          detached: true,
          windowsHide: true,
        }));
      } finally {
        closeSync(log);
      }
      const first = await withAbort(Promise.race([
        waitUntil(status, 15_000, signal),
        foreground.done.then(({ error }) => { throw error ?? new Error('Daemon exited before becoming ready'); }),
      ]), signal);
      if (!first) throw new Error('Daemon startup timed out');
      activePid = first.pid;

      enabling = true;
      // Enabling the network restarts the daemon. The replacement writes to
      // the instance's data log, which is combined with the foreground log.
      await cli('network', 'on');
      const online = await waitUntil(async () => {
        const current = await status();
        return current?.network?.state === 'on' ? current : null;
      }, 15_000, signal);
      if (!online) throw new Error('Timed out waiting for the daemon with networking enabled');
      activePid = online.pid;
      enabling = false;
      return build;
    },
    async close() {
      if (!foreground) return;
      if (enabling) {
        // If interrupted between the network command and restart, let the
        // replacement appear before asking the isolated daemon to stop.
        const online = await waitUntil(async () => {
          const current = await status();
          return current?.network?.state === 'on' ? current : null;
        }, 5000);
        if (online) activePid = online.pid;
      }
      const current = await status();
      const pids = new Set([current?.pid, activePid, foreground.child.pid].filter(Boolean));
      await cli('daemon', 'stop').catch(() => {});
      await waitUntil(() => [...pids].every(pid => !processExists(pid)), 3000);
      for (const pid of pids) {
        if (!processExists(pid)) continue;
        try {
          await killTree(pid);
        } catch (error) {
          process.kill(pid, 'SIGKILL');
          throw error;
        }
      }
      await foreground.done;
    },
    async collectLog() {
      const logs = await Promise.all([foregroundLog, stateLog].filter(Boolean).map(readOptional));
      const log = logs.join('').replace(/([?&]token=)[^\s"&]+/g, '$1<redacted>');
      await writeFile(logPath, log);
      return log;
    },
  };
}

function readOptional(path) {
  return readFile(path, 'utf8').catch(error => {
    if (error.code !== 'ENOENT') throw error;
    return '';
  });
}

const mimeTypes = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.mjs': 'text/javascript; charset=utf-8',
  '.wasm': 'application/wasm',
  '.json': 'application/json',
};

export async function serveLab({ mistlib, mistlibWeb }, directory = labDir) {
  const mounts = new Map([['page', await realpath(join(directory, 'page'))]]);
  if (mistlib) mounts.set('mistlib', await realpath(mistlib));
  if (mistlibWeb) mounts.set('mistlib-web', await realpath(mistlibWeb));
  const server = createServer(async (request, response) => {
    try {
      const { pathname } = new URL(request.url, 'http://127.0.0.1');
      const [, mount, ...parts] = decodeURIComponent(pathname).split('/');
      let file;
      if (pathname === '/pattern.mjs') file = join(directory, 'pattern.mjs');
      else {
        const root = mounts.get(mount);
        if (!root || parts.some(part => part.includes('\\') || part === '..')) {
          throw new Error('Unknown path');
        }
        file = await realpath(resolve(root, parts.join('/')));
        const path = relative(root, file);
        if (isAbsolute(path) || path === '..' || path.startsWith('..' + sep)) throw new Error('Outside mount');
      }
      const body = await readFile(file);
      response.writeHead(200, { 'Content-Type': mimeTypes[extname(file)] ?? 'application/octet-stream' });
      response.end(body);
    } catch {
      response.writeHead(404).end();
    }
  });
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', resolve);
  });
  return {
    origin: `http://127.0.0.1:${server.address().port}`,
    close: () => new Promise((resolve, reject) => {
      server.close(error => error ? reject(error) : resolve());
      server.closeAllConnections();
    }),
  };
}

async function analyzerWorker() {
  // Keep handles to FFmpeg inside the disposable worker so it can terminate
  // its children even on Windows systems that deny taskkill's process lookup.
  const children = new Set();
  const spawnProcess = spawn;
  childProcess.spawn = (...args) => {
    const child = spawnProcess(...args);
    if (child.pid) children.add(child);
    child.once('close', () => children.delete(child));
    return child;
  };
  syncBuiltinESMExports();
  let stopping = false;
  async function stop() {
    if (stopping) return;
    stopping = true;
    await Promise.all([...children].map(async child => {
      const exited = once(child, 'close');
      child.kill();
      await exited;
    }));
    process.exit(1);
  }
  process.once('disconnect', stop);
  process.once('message', async jobs => {
    const results = await Promise.all(jobs.map(async job => {
      try {
        const { analyzeRtsp, analyzeProbe } = await import('./analyze.mjs');
        return [job.key ?? job.transport, { metrics: await (job.reader === 'ffmpeg' ? analyzeRtsp(job) : analyzeProbe(job)) }];
      } catch (error) {
        return [job.key ?? job.transport, { error: error.message }];
      }
    }));
    if (!stopping && process.connected) {
      process.off('disconnect', stop);
      process.send(Object.fromEntries(results), () => process.disconnect());
    }
  });
}

function startAnalyzers(jobs) {
  // A child process lets an interrupted run stop ffmpeg even while analyzeRtsp
  // is awaiting its measurement window.
  const worker = childState(fork(script, ['--analyzer-worker'], {
    detached: true,
    execArgv: [],
    windowsHide: true,
    stdio: ['ignore', 'ignore', 'inherit', 'ipc'],
  }));
  let results;
  let sendError;
  worker.child.once('message', message => { results = message; });
  worker.child.send(jobs, error => { sendError = error; });
  return {
    result: worker.done.then(exit => results
      ? { results }
      : { error: exit.error?.message ?? sendError?.message ?? `Analyzer worker exited (${exit.signal ?? exit.code})` }),
    async close() {
      if (worker.child.exitCode === null && worker.child.signalCode === null) {
        if (worker.child.connected) worker.child.disconnect();
        const stopped = await Promise.race([worker.done, delay(3000, null, { ref: false })]);
        if (!stopped) {
          try {
            await killTree(worker.child.pid);
          } catch (error) {
            worker.child.kill('SIGKILL');
            throw error;
          }
        }
      }
      await worker.done;
    },
  };
}

async function waitForLock(daemon, nodeId, samples, signal) {
  const lockSignal = AbortSignal.any([signal, AbortSignal.timeout(lockTimeoutMs)]);
  try {
    return await waitUntil(async () => {
      const status = await daemon.cli('stream', 'status');
      lockSignal.throwIfAborted();
      const sample = { t: Date.now(), status };
      samples.push(sample);
      return status.publisher === nodeId ? sample : null;
    }, lockTimeoutMs, lockSignal, 1000);
  } catch (error) {
    signal.throwIfAborted();
    if (!lockSignal.aborted) throw error;
    return null;
  }
}

async function sampleStream(daemon, samples, signal) {
  while (!signal.aborted) {
    await delay(1000, undefined, { signal });
    const status = await daemon.cli('stream', 'status');
    if (!signal.aborted) samples.push({ t: Date.now(), status });
  }
}

const browserInfo = `(async () => ({
  userAgent: navigator.userAgent,
  fullVersionList: (await navigator.userAgentData?.getHighEntropyValues(['fullVersionList']))?.fullVersionList,
}))()`;

async function setRtspPort(daemon) {
  // Independent loopback ports avoid disturbing the user's stable stream
  // or colliding with the other daemon's local RTSP server.
  const listener = createServer();
  await new Promise((resolve, reject) => {
    listener.once('error', reject);
    listener.listen(0, '127.0.0.1', resolve);
  });
  const { port } = listener.address();
  await new Promise((resolve, reject) => listener.close(error => error ? reject(error) : resolve()));
  await daemon.cli('config', 'set', 'stream.rtsp_url', `rtsp://127.0.0.1:${port}/stream`);
}

async function ensureProbe(signal) {
  if (!windows) throw new Error('MF and window readers require Windows');
  if (!existsSync(probeBin)) {
    console.error('stream-lab: building the standalone stream-probe');
    await exec('cargo', ['build', '--release', '--locked', '--manifest-path',
      join(repoDir, 'tools', 'stream-probe', 'Cargo.toml'), '--target-dir', probeTarget],
    { cwd: repoDir, windowsHide: true, signal });
  }
  return probeBin;
}

async function waitForViewer(options, url, transports, signal) {
  console.error('stream-lab: relay is ready. Open the pattern in the viewer manually:');
  for (const transport of transports) {
    console.error(`  ${transport}: ${url.replace(/^rtsp:/, transport === 'udp' ? 'rtspu:' : 'rtspt:')}`);
  }
  console.error(`  automatic: ${url}`);
  console.error(`stream-lab: will observe only the "${viewerTitles[options.viewer]}" window; keep the video front-facing and visible.`);
  if (options.waitSecs !== null) {
    await delay(options.waitSecs * 1000, undefined, { signal });
  } else {
    if (!process.stdin.isTTY) throw new Error('Viewer mode without a terminal requires --wait-secs');
    const prompt = createInterface({ input: process.stdin, output: process.stderr });
    try {
      await prompt.question('Press Enter when the pattern is visible (Ctrl+C to abort): ', { signal });
    } finally {
      prompt.close();
    }
  }
}

async function runScenario(order, options, signal) {
  const native = options.sender === 'native';
  const outDir = join(options.out, order);
  const scenario = {
    order,
    expectedSignalingState: signaling[order],
    observedSignalingState: null,
    observedOrder: null,
    status: 'error',
    locked: false,
    room: randomUUID(),
    browserNodeId: native ? null : browserNodeId(order),
    streamSamples: [],
    transports: {},
  };
  let stateDir;
  let daemon;
  let sharer;
  let sharerStateDir;
  let browser;
  let server;
  let page;
  let analyzers;
  let viewerAnalyzer;
  try {
    await mkdir(outDir, { recursive: true });
    stateDir = await mkdtemp(join(tmpdir(), 'mistl-stream-lab-'));
    if (options.keep) scenario.stateDir = stateDir;
    daemon = createDaemon(options.bin, stateDir, outDir);
    scenario.mistl = await daemon.start(signal);
    const { did } = await daemon.cli('key', 'did');
    scenario.nativeNodeId = createHash('sha256').update(did).digest('hex').slice(0, 16);
    if (!native) {
      const ordered = order === 'browser-first'
        ? scenario.browserNodeId < scenario.nativeNodeId
        : scenario.nativeNodeId < scenario.browserNodeId;
      if (!ordered) throw new Error('Could not choose a UUID that sorts after this native node ID. Retry with a fresh identity.');
    } else {
      await setRtspPort(daemon);
    }
    const relay = await daemon.relay(scenario.room, signal);
    scenario.rtspUrl = relay.rtsp_url;
    if (!scenario.rtspUrl?.startsWith('rtsp://')) throw new Error('Relay did not return an rtsp_url');
    signal.throwIfAborted();

    const { findBrowserExecutable, launchBrowser, openPage } = await import('./browser.mjs');
    server = await serveLab(options);
    const executable = findBrowserExecutable();
    const url = new URL('/page/index.html', server.origin);
    const title = native ? `Stream Lab ${randomUUID()}` : undefined;
    url.search = new URLSearchParams(native
      ? { ...options.page, sender: 'native', title }
      : { ...options.page, room: scenario.room, node: scenario.browserNodeId });
    browser = await launchBrowser({
      executable,
      headless: !native && !options.headed,
      userDataDir: join(stateDir, 'browser'),
      extraArgs: [`--window-size=${options.page.w},${options.page.h}`],
      appUrl: native ? url.href : undefined,
    });
    signal.throwIfAborted();
    page = await withAbort(openPage(browser, url.href, { app: native }), signal);
    scenario.browser = { executable, ...await withAbort(page.evaluate(browserInfo), signal) };
    const senderSignal = AbortSignal.any([signal, AbortSignal.timeout(lockTimeoutMs)]);
    if (native) {
      const ready = await withAbort(page.waitFor(
        `['drawing', 'error'].includes(window.__lab?.state) && window.__lab.state`, lockTimeoutMs,
      ), senderSignal);
      if (ready === 'error') throw new Error(await withAbort(page.evaluate('window.__lab.error'), senderSignal));
      scenario.window = await page.fitWindow(options.page.w, options.page.h);
      scenario.window.title = title;
      sharerStateDir = await mkdtemp(join(tmpdir(), 'mistl-stream-lab-sharer-'));
      if (options.keep) scenario.sharerStateDir = sharerStateDir;
      sharer = createDaemon(options.bin, sharerStateDir, outDir, 'lab-sharer', 'sharer.log');
      await sharer.start(signal);
      const { did } = await sharer.cli('key', 'did');
      scenario.sharerNodeId = createHash('sha256').update(did).digest('hex').slice(0, 16);
      await setRtspPort(sharer);
      await sharer.cli('config', 'set', 'stream.encoder', options.encoder);
      await sharer.cli('config', 'set', 'stream.frame_rate', String(options.page.fps));
      await sharer.cli('config', 'set', 'stream.max_width', String(options.page.w));
      scenario.publishedAt = Date.now();
      await sharer.share(scenario.room, title, signal);
      scenario.sharerStatus = await sharer.cli('stream', 'status');
    } else {
      const ready = await withAbort(page.waitFor(
        `['joined', 'error'].includes(window.__lab?.state) && window.__lab.state`, lockTimeoutMs,
      ), senderSignal);
      if (ready === 'error') throw new Error(await withAbort(page.evaluate('window.__lab.error'), senderSignal));
      await withAbort(page.evaluate('window.__lab.startCapture()', { userGesture: true }), senderSignal);
      const sender = await withAbort(page.evaluate(
        '({ state: window.__lab.state, error: window.__lab.error, publishedAt: window.__lab.publishedAt })',
      ), senderSignal);
      if (sender.error || !Number.isFinite(sender.publishedAt)) {
        throw new Error(sender.error ?? 'Sender did not publish a video track');
      }
      scenario.publishedAt = sender.publishedAt;
    }
    const lock = await waitForLock(daemon, native ? scenario.sharerNodeId : scenario.browserNodeId, scenario.streamSamples, signal);
    if (!lock) {
      scenario.status = 'no_lock';
      return scenario;
    }
    scenario.locked = true;
    scenario.lockedAt = lock.t;

    const transports = options.transport === 'both' ? ['udp', 'tcp'] : [options.transport];
    const jobs = await Promise.all(options.readers.flatMap(reader => transports.map(async transport => {
      const key = reader === 'ffmpeg' ? transport : `mf-${transport}`;
      const outDirForTransport = join(outDir, key);
      await mkdir(outDirForTransport, { recursive: true });
      return {
        key, reader,
        url: scenario.rtspUrl, transport, durationMs: options.durationMs,
        startedAt: scenario.publishedAt, expectedFps: options.page.fps, outDir: outDirForTransport,
        windowGeometry: scenario.window,
        probe: options.probe, lowLatency: options.mfLowLatency, bufferSecs: options.mfBufferSecs,
      };
    })));
    signal.throwIfAborted();
    analyzers = startAnalyzers(jobs);
    const sampling = new AbortController();
    const sampleTask = sampleStream(daemon, scenario.streamSamples, sampling.signal).catch(error => {
      if (!sampling.signal.aborted) scenario.streamSampleError = error.message;
    });
    try {
      // Start automatic readers at lock, as in an unattended run. Human
      // interaction time must not inflate their publication-to-frame startup.
      const automatic = withAbort(analyzers.result, signal);
      const viewer = options.viewer ? (async () => {
        await waitForViewer(options, scenario.rtspUrl, transports, signal);
        viewerAnalyzer = startAnalyzers([{
          key: 'viewer', reader: 'window', title: viewerTitles[options.viewer], roi: options.roi,
          probe: options.probe, durationMs: options.durationMs, expectedFps: options.page.fps,
          outDir: join(outDir, 'viewer'),
        }]);
        return withAbort(viewerAnalyzer.result, signal);
      })() : Promise.resolve({ results: {} });
      const [{ results, error }, observation] = await Promise.all([automatic, viewer]);
      if (!results) throw new Error(error);
      scenario.transports = { ...results, ...(observation.results ?? { viewer: { error: observation.error } }) };
      scenario.status = 'ok';
      if (sharer) scenario.sharerStatus = await sharer.cli('stream', 'status');
    } finally {
      sampling.abort();
      await sampleTask;
    }
  } catch (error) {
    scenario.status = signal.aborted ? 'interrupted' : 'error';
    scenario.error = signal.aborted ? signal.reason.message : error.message;
  } finally {
    async function cleanup(name, action) {
      try {
        await action();
      } catch (error) {
        (scenario.cleanupErrors ??= []).push(`${name}: ${error.message}`);
        if (!signal.aborted) scenario.status = 'error';
      }
    }
    if (page) {
      scenario.browserConsole = page.consoleMessages;
      if (!signal.aborted) {
        await cleanup('browser stats', async () => {
          scenario.sender = await withAbort(page.evaluate(
            `window.__lab && (({ state, error, framesDrawn, publishedAt, encodingApplied, stats, log, selfCheck }) =>
              ({ state, error, framesDrawn, publishedAt, encodingApplied, stats, log, selfCheck }))(window.__lab)`,
          ), AbortSignal.any([signal, AbortSignal.timeout(5000)]));
        });
      }
    }
    await Promise.all([
      cleanup('analyzers', () => analyzers?.close()),
      cleanup('viewer analyzer', () => viewerAnalyzer?.close()),
      cleanup('sharer', () => sharer?.close()),
      cleanup('daemon', () => daemon?.close()),
    ]);
    await cleanup('browser', () => browser?.close());
    await cleanup('HTTP server', () => server?.close());
    if (daemon) {
      await cleanup('daemon log', async () => {
        const log = await daemon.collectLog();
        if (native) return;
        scenario.observedSignalingState = firstSignalingState(log, scenario.browserNodeId);
        scenario.observedOrder = Object.keys(signaling).find(
          order => signaling[order] === scenario.observedSignalingState,
        ) ?? null;
      });
    }
    if (sharer) {
      await cleanup('sharer log', async () => {
        scenario.nativeCapture = parseNativeCapture(await sharer.collectLog(), scenario.sharerStatus?.encoder);
      });
    }
    if (sharerStateDir && !options.keep) {
      await cleanup('sharer state directory', () => rm(sharerStateDir, { recursive: true, force: true, maxRetries: 5 }));
    }
    if (stateDir && !options.keep) {
      await cleanup('state directory', () => rm(stateDir, { recursive: true, force: true, maxRetries: 5 }));
    }
  }
  return scenario;
}

async function readVersions(options) {
  const [wasm, web] = await Promise.all([
    readFile(join(options.mistlib, 'package.json'), 'utf8'),
    readFile(join(options.mistlibWeb, 'package.json'), 'utf8'),
  ]);
  return { wasmVersion: JSON.parse(wasm).version, webVersion: JSON.parse(web).version };
}

async function main(args) {
  const options = parseOptions(args);
  if (!options) {
    process.stdout.write(usage);
    return;
  }
  const controller = new AbortController();
  const stop = name => () => {
    controller.abort(new Error(name));
    process.exitCode = name === 'SIGINT' ? 130 : 143;
  };
  const onInterrupt = stop('SIGINT');
  const onTerminate = stop('SIGTERM');
  process.on('SIGINT', onInterrupt);
  process.on('SIGTERM', onTerminate);
  try {
    await mkdir(options.out, { recursive: true });
    const report = {
      startedAt: new Date().toISOString(),
      params: options,
      environment: { node: process.version, platform: process.platform, arch: process.arch },
      scenarios: [],
    };
    try {
      if (options.readers.includes('mf') || options.viewer) options.probe = await ensureProbe(controller.signal);
      if (options.sender === 'native') {
        if (!windows) throw new Error('Native window capture requires Windows');
      } else {
        Object.assign(options, await resolveMistlibPackages(options, process.env, controller.signal));
        report.environment.mistlib = await readVersions(options);
      }
      const orders = options.sender === 'native' ? ['native']
        : options.order === 'both' ? Object.keys(signaling) : [options.order];
      for (const order of orders) {
        controller.signal.throwIfAborted();
        console.error(`stream-lab: ${order}`);
        report.scenarios.push(await runScenario(order, options, controller.signal));
      }
      controller.signal.throwIfAborted();
    } catch (error) {
      report.error = error.message;
      console.error(`stream-lab: ${report.error}`);
    }
    report.environment.mistl = report.scenarios.find(scenario => scenario.mistl)?.mistl;
    report.environment.browser = report.scenarios.find(scenario => scenario.browser)?.browser;
    const summary = summarize(report);
    report.passed = summary.passed;
    await Promise.all([
      writeFile(join(options.out, 'report.json'), JSON.stringify(report, null, 2) + '\n'),
      writeFile(join(options.out, 'summary.md'), summary.markdown),
    ]);
    process.stdout.write(summary.markdown);
    console.error(`stream-lab: report written to ${options.out}`);
    if (!summary.passed && !process.exitCode) process.exitCode = 1;
  } finally {
    process.off('SIGINT', onInterrupt);
    process.off('SIGTERM', onTerminate);
  }
}

export async function runCli(args) {
  try {
    if (process.send && process.argv[2] === '--analyzer-worker') await analyzerWorker();
    else await main(args);
  } catch (error) {
    console.error(`stream-lab: ${error.message}`);
    if (!process.exitCode) process.exitCode = 1;
  }
}

if (process.argv[1] && resolve(process.argv[1]) === script) await runCli(process.argv.slice(2));
