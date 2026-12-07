// Measures a Minecraft Java Edition server with the Server List Ping: per
// attempt, the TCP connect time, the status request/response round trip and
// the ping/pong round trip. Run it once against the server directly and once
// through a mistl tunnel's local port with the same settings, then compare
// the two JSON reports. A recovery mode measures how long the server takes
// to answer again after the path is cut (see docs/minecraft-tunnel.md).
//
// No dependencies beyond Node.js. Each attempt opens a new TCP connection,
// sends the handshake + status request, waits for the status JSON, sends a
// ping and waits for the matching pong, then closes. Every attempt has a
// timeout, and responses are size-limited, so a silent, truncated or
// malformed reply ends that attempt instead of hanging or buffering without
// bound.
//
// Reports never contain the host or IP, room, node id, player names or the
// server description: the status JSON is only checked for validity and its
// size is kept.
//
// Usage:
//   node scripts/minecraft-ping.mjs [--host 127.0.0.1] [--port 25565]
//        [--count 20] [--interval-ms 1000] [--timeout-ms 5000]
//        [--max-bytes 262144] [--protocol-version -1] [--label direct]
//        [--json] [--out report.json]
//   node scripts/minecraft-ping.mjs --recover [--interval-ms 500]
//        [--timeout-ms 3000] [--max-wait-ms 300000] [--json] [--out file]
//   node scripts/minecraft-ping.mjs --compare direct.json tunnel.json [--json]
// Exit status: 0 when every planned attempt succeeded (recover: when the
// server answered again), 1 otherwise, 2 for invalid arguments.
import { randomBytes } from 'node:crypto';
import { readFileSync, writeFileSync } from 'node:fs';
import net from 'node:net';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import { fileURLToPath } from 'node:url';
import {
  DEFAULT_MAX_BYTES,
  FrameReader,
  METRICS,
  ProtocolError,
  compareReports,
  handshakePacket,
  isPong,
  isRecoveryFinished,
  newRecovery,
  observeProbe,
  parseStatusResponse,
  pingPacket,
  recoveryResult,
  round2,
  statusRequestPacket,
  summarize,
} from './minecraft-ping-lib.mjs';

export const USAGE = `Usage:
  node scripts/minecraft-ping.mjs [options]            measure status and ping round trips
  node scripts/minecraft-ping.mjs --recover [options]  measure time until the server answers again
  node scripts/minecraft-ping.mjs --compare A.json B.json

Options:
  --host <host>             server host (default 127.0.0.1)
  --port <port>             server port (default 25565)
  --count <n>               planned attempts in ping mode (default 20, max 10000)
  --interval-ms <ms>        wait between attempts (default 1000; recover: 500)
  --timeout-ms <ms>         limit for one attempt (default 5000; recover: 3000)
  --max-bytes <n>           largest accepted packet (default ${DEFAULT_MAX_BYTES})
  --protocol-version <n>    handshake protocol version (default -1)
  --max-wait-ms <ms>        recover: give up after this long (default 300000)
  --label <name>            name stored in the report, e.g. direct or tunnel
                            (letters, digits, . _ -; up to 32)
  --json                    print the JSON report instead of the table
  --out <file>              also write the JSON report to a file
  --help                    show this help`;

export class UsageError extends Error {}

const INTEGER_OPTIONS = {
  '--port': ['port', 1, 65535],
  '--count': ['count', 1, 10000],
  '--interval-ms': ['intervalMs', 0, 3_600_000],
  '--timeout-ms': ['timeoutMs', 1, 600_000],
  '--max-bytes': ['maxBytes', 64, 16 * 1024 * 1024],
  '--protocol-version': ['protocolVersion', -1, 0x7fffffff],
  '--max-wait-ms': ['maxWaitMs', 1, 86_400_000],
};

export function parseArgs(argv) {
  const opts = {
    mode: 'ping',
    host: '127.0.0.1',
    port: 25565,
    count: 20,
    intervalMs: null,
    timeoutMs: null,
    maxBytes: DEFAULT_MAX_BYTES,
    protocolVersion: -1,
    maxWaitMs: 300_000,
    label: null,
    json: false,
    out: null,
    compare: null,
    help: false,
  };
  const value = (i, name) => {
    if (i >= argv.length) throw new UsageError(`${name} needs a value`);
    return argv[i];
  };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg in INTEGER_OPTIONS) {
      const [key, min, max] = INTEGER_OPTIONS[arg];
      const raw = value(++i, arg);
      if (!/^-?\d+$/.test(raw)) throw new UsageError(`${arg} must be an integer`);
      const n = Number(raw);
      if (n < min || n > max) throw new UsageError(`${arg} must be between ${min} and ${max}`);
      opts[key] = n;
    } else if (arg === '--host') {
      const host = value(++i, arg);
      const bytes = Buffer.byteLength(host, 'utf8');
      if (bytes === 0 || bytes > 255 || /\s/.test(host)) {
        throw new UsageError('--host must be 1-255 bytes without spaces');
      }
      opts.host = host;
    } else if (arg === '--label') {
      const label = value(++i, arg);
      if (!/^[A-Za-z0-9._-]{1,32}$/.test(label)) {
        throw new UsageError('--label may use letters, digits, . _ - (up to 32)');
      }
      opts.label = label;
    } else if (arg === '--out') {
      opts.out = value(++i, arg);
    } else if (arg === '--json') {
      opts.json = true;
    } else if (arg === '--recover') {
      opts.mode = 'recover';
    } else if (arg === '--compare') {
      opts.mode = 'compare';
      opts.compare = [value(++i, arg), value(++i, arg)];
    } else if (arg === '--help' || arg === '-h') {
      opts.help = true;
    } else {
      throw new UsageError(`unknown argument: ${arg}`);
    }
  }
  opts.intervalMs ??= opts.mode === 'recover' ? 500 : 1000;
  opts.timeoutMs ??= opts.mode === 'recover' ? 3000 : 5000;
  return opts;
}

// Error codes only: Node's messages embed the address that was dialled.
export function errorReason(error) {
  switch (error?.code) {
    case 'ECONNREFUSED':
      return 'refused';
    case 'ECONNRESET':
    case 'EPIPE':
      return 'reset';
    case 'EHOSTUNREACH':
    case 'ENETUNREACH':
    case 'ENETDOWN':
      return 'unreachable';
    case 'ENOTFOUND':
    case 'EAI_AGAIN':
      return 'dns';
    case 'ETIMEDOUT':
      return 'os_timeout';
    default:
      return 'error';
  }
}

// One attempt. `connect` returns a net.Socket-like object (events
// 'connect', 'data', 'end', 'close', 'error'; methods write and destroy), so
// tests can pass a fake socket instead of dialling. Resolves, never rejects.
export function probeOnce({
  host,
  port,
  timeoutMs,
  maxBytes = DEFAULT_MAX_BYTES,
  protocolVersion = -1,
  connect = options => net.connect(options),
  now = () => performance.now(),
  payload = randomBytes(8),
}) {
  return new Promise(resolve => {
    const startedAt = now();
    const attempt = {
      outcome: null,
      reason: null,
      stage: 'connect',
      connect_ms: null,
      status_ms: null,
      ping_ms: null,
      response_bytes: null,
      started_at: startedAt,
      ended_at: null,
    };
    const reader = new FrameReader({ maxBytes });
    let socket = null;
    let done = false;
    let sentAt = 0;

    const finish = (outcome, reason) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      attempt.outcome = outcome;
      attempt.reason = reason;
      attempt.ended_at = now();
      if (outcome === 'ok') attempt.stage = null;
      try {
        socket?.destroy();
      } catch {
        // Already gone.
      }
      resolve(attempt);
    };
    const timer = setTimeout(() => finish('timeout', 'timeout'), timeoutMs);

    const onPacket = packet => {
      if (attempt.stage === 'status') {
        attempt.response_bytes = parseStatusResponse(packet).jsonBytes;
        attempt.status_ms = round2(now() - sentAt);
        attempt.stage = 'ping';
        sentAt = now();
        socket.write(pingPacket(payload));
      } else if (attempt.stage === 'ping') {
        if (!isPong(packet, payload)) throw new ProtocolError('malformed', 'unexpected pong');
        attempt.ping_ms = round2(now() - sentAt);
        finish('ok', null);
      }
    };

    try {
      socket = connect({ host, port });
    } catch (error) {
      finish('failed', errorReason(error));
      return;
    }
    socket.setNoDelay?.(true);
    socket.on('connect', () => {
      if (done) return;
      attempt.connect_ms = round2(now() - startedAt);
      attempt.stage = 'status';
      sentAt = now();
      try {
        socket.write(Buffer.concat([handshakePacket({ host, port, protocolVersion }), statusRequestPacket()]));
      } catch (error) {
        finish('failed', errorReason(error));
      }
    });
    socket.on('data', chunk => {
      if (done) return;
      try {
        for (const packet of reader.push(chunk)) {
          if (done) return;
          onPacket(packet);
        }
      } catch (error) {
        finish('failed', error instanceof ProtocolError ? error.reason : errorReason(error));
      }
    });
    socket.on('end', () => finish('failed', 'closed'));
    socket.on('close', () => finish('failed', 'closed'));
    socket.on('error', error => finish('failed', errorReason(error)));
  });
}

export function sleep(ms, signal) {
  return new Promise(resolve => {
    if (signal?.aborted || ms <= 0) return resolve();
    const timer = setTimeout(done, ms);
    function done() {
      clearTimeout(timer);
      signal?.removeEventListener('abort', done);
      resolve();
    }
    signal?.addEventListener('abort', done, { once: true });
  });
}

function probeOptions(opts) {
  return {
    host: opts.host,
    port: opts.port,
    timeoutMs: opts.timeoutMs,
    maxBytes: opts.maxBytes,
    protocolVersion: opts.protocolVersion,
  };
}

export async function runPing(opts, { probe = probeOnce, wait = sleep, signal, onAttempt } = {}) {
  const attempts = [];
  for (let i = 0; i < opts.count; i++) {
    if (signal?.aborted) break;
    if (i > 0) {
      await wait(opts.intervalMs, signal);
      if (signal?.aborted) break;
    }
    const attempt = { index: i + 1, ...(await probe(probeOptions(opts))) };
    attempts.push(attempt);
    onAttempt?.(attempt);
  }
  return attempts;
}

export async function runRecover(opts, { probe = probeOnce, wait = sleep, signal, onAttempt, now = () => performance.now() } = {}) {
  const state = newRecovery();
  const start = now();
  let index = 0;
  while (!signal?.aborted && now() - start < opts.maxWaitMs) {
    const attempt = { index: ++index, ...(await probe(probeOptions(opts))) };
    observeProbe(state, attempt);
    onAttempt?.(attempt, state.phase);
    if (isRecoveryFinished(state)) break;
    await wait(opts.intervalMs, signal);
  }
  return state;
}

export function targetKind(host) {
  const h = host.toLowerCase().replace(/^\[|\]$/g, '');
  return h === 'localhost' || h === '::1' || /^127\.\d+\.\d+\.\d+$/.test(h) ? 'loopback' : 'remote';
}

function settingsOf(opts) {
  const settings = {
    interval_ms: opts.intervalMs,
    timeout_ms: opts.timeoutMs,
    max_bytes: opts.maxBytes,
    protocol_version: opts.protocolVersion,
  };
  if (opts.mode === 'ping') settings.count = opts.count;
  else settings.max_wait_ms = opts.maxWaitMs;
  return settings;
}

const ATTEMPT_FIELDS = ['index', 'outcome', 'reason', 'stage', 'connect_ms', 'status_ms', 'ping_ms', 'response_bytes'];

function reportHead(opts, startedAtMs, interrupted) {
  return {
    tool: 'minecraft-ping',
    format: 1,
    mode: opts.mode,
    label: opts.label,
    // Only the kind of address and the port: never the host itself.
    target: { kind: targetKind(opts.host), port: opts.port },
    settings: settingsOf(opts),
    started_at: new Date(startedAtMs).toISOString(),
    interrupted,
  };
}

export function buildPingReport(opts, attempts, { startedAtMs = Date.now(), interrupted = false } = {}) {
  return {
    ...reportHead(opts, startedAtMs, interrupted),
    summary: summarize(attempts, opts.count),
    attempts: attempts.map(a => Object.fromEntries(ATTEMPT_FIELDS.map(k => [k, a[k] ?? null]))),
  };
}

export function buildRecoverReport(opts, state, { startedAtMs = Date.now(), interrupted = false } = {}) {
  return { ...reportHead(opts, startedAtMs, interrupted), result: recoveryResult(state) };
}

const fmtMs = v => (v == null ? '-' : `${v.toFixed(2)} ms`);
const pad = (s, n) => String(s).padStart(n);

function headline(report) {
  const label = report.label ? ` [${report.label}]` : '';
  return `Minecraft Java server list ping${label}: ${report.target.kind} port ${report.target.port}`;
}

export function formatPingReport(report) {
  const s = report.summary;
  const rate = s.success_rate == null ? '-' : `${(s.success_rate * 100).toFixed(1)}%`;
  const lines = [
    headline(report),
    `planned ${s.planned}  ok ${s.ok}  failed ${s.failed}  timeout ${s.timeout}  not run ${s.not_run}  success ${rate}`,
    '',
    `${'(successful attempts)'.padEnd(22)}${pad('median', 12)}${pad('p95', 12)}${pad('min', 12)}${pad('max', 12)}${pad('n', 6)}`,
  ];
  const names = { connect_ms: 'TCP connect', status_ms: 'status round trip', ping_ms: 'ping round trip' };
  for (const m of METRICS) {
    const d = s[m];
    lines.push(`${names[m].padEnd(22)}${pad(fmtMs(d.median), 12)}${pad(fmtMs(d.p95), 12)}${pad(fmtMs(d.min), 12)}${pad(fmtMs(d.max), 12)}${pad(d.n, 6)}`);
  }
  const reasons = Object.entries(s.failure_reasons);
  if (reasons.length > 0) {
    lines.push('', `failures: ${reasons.map(([r, n]) => `${r} ${n}`).join(', ')}`);
  }
  if (report.interrupted) lines.push('', 'interrupted: attempts not run still count as unsuccessful');
  return lines.join('\n');
}

export function formatRecoverReport(report) {
  const r = report.result;
  const lines = [headline(report), `result: ${r.outcome}`];
  if (r.outcome === 'recovered') {
    lines.push(`answered again ${fmtMs(r.recovery_ms)} after the first failed probe`);
    lines.push(`${fmtMs(r.gap_ms)} since the last success before the outage`);
  }
  lines.push(`probes: ok ${r.probes.ok}  failed ${r.probes.failed}  timeout ${r.probes.timeout}`);
  lines.push(`resolution: about ${report.settings.interval_ms} ms (probe interval) plus probe time`);
  return lines.join('\n');
}

export function formatComparison(cmp) {
  const a = cmp.a_label ?? 'A';
  const b = cmp.b_label ?? 'B';
  const pct = v => (v == null ? '-' : `${(v * 100).toFixed(1)}%`);
  const sign = v => (v == null ? '-' : `${v >= 0 ? '+' : ''}${v.toFixed(2)} ms`);
  const lines = [`compare ${a} -> ${b} (difference = ${b} - ${a})`];
  if (cmp.mismatched_settings.length > 0) {
    lines.push(`warning: settings differ (${cmp.mismatched_settings.join(', ')}); results are not comparable`);
  }
  lines.push(`success rate: ${pct(cmp.success_rate.a)} -> ${pct(cmp.success_rate.b)}`, '');
  lines.push(`${''.padEnd(12)}${pad(`median ${a}`, 16)}${pad(`median ${b}`, 16)}${pad('diff', 14)}${pad(`p95 ${a}`, 16)}${pad(`p95 ${b}`, 16)}${pad('diff', 14)}`);
  for (const m of METRICS) {
    const d = cmp.metrics[m];
    lines.push(`${m.padEnd(12)}${pad(fmtMs(d.a_median), 16)}${pad(fmtMs(d.b_median), 16)}${pad(sign(d.delta_median), 14)}${pad(fmtMs(d.a_p95), 16)}${pad(fmtMs(d.b_p95), 16)}${pad(sign(d.delta_p95), 14)}`);
  }
  return lines.join('\n');
}

function progressLine(attempt, phase) {
  const parts = [`#${attempt.index} ${attempt.outcome}`];
  if (attempt.outcome !== 'ok') parts.push(`(${attempt.reason} at ${attempt.stage})`);
  for (const m of METRICS) if (attempt[m] != null) parts.push(`${m.replace('_ms', '')} ${attempt[m].toFixed(2)} ms`);
  if (phase) parts.push(`[${phase}]`);
  return parts.join('  ');
}

function emit(report, opts, format) {
  const json = JSON.stringify(report, null, 2);
  if (opts.out) writeFileSync(opts.out, `${json}\n`);
  console.log(opts.json ? json : format(report));
}

function readReport(file) {
  try {
    return JSON.parse(readFileSync(file, 'utf8'));
  } catch (error) {
    throw new UsageError(`cannot read report ${file}: ${error.code ?? error.message}`);
  }
}

export async function main(argv) {
  let opts;
  try {
    opts = parseArgs(argv);
  } catch (error) {
    if (!(error instanceof UsageError)) throw error;
    console.error(`error: ${error.message}\n\n${USAGE}`);
    return 2;
  }
  if (opts.help) {
    console.log(USAGE);
    return 0;
  }

  if (opts.mode === 'compare') {
    let cmp;
    try {
      cmp = compareReports(readReport(opts.compare[0]), readReport(opts.compare[1]));
    } catch (error) {
      console.error(`error: ${error.message}`);
      return 2;
    }
    console.log(opts.json ? JSON.stringify(cmp, null, 2) : formatComparison(cmp));
    return 0;
  }

  // First Ctrl+C stops after the current attempt and still prints the
  // report; a second one exits at once.
  const abort = new AbortController();
  const onSigint = () => {
    if (abort.signal.aborted) process.exit(130);
    abort.abort();
    console.error('stopping after the current attempt (Ctrl+C again to quit now)');
  };
  process.on('SIGINT', onSigint);
  const startedAtMs = Date.now();
  try {
    if (opts.mode === 'recover') {
      console.error('probing; cut the connection now, then restore it (Ctrl+C to stop)');
      const state = await runRecover(opts, {
        signal: abort.signal,
        onAttempt: (a, phase) => console.error(progressLine(a, phase)),
      });
      const report = buildRecoverReport(opts, state, { startedAtMs, interrupted: abort.signal.aborted });
      emit(report, opts, formatRecoverReport);
      return report.result.outcome === 'recovered' ? 0 : 1;
    }
    const attempts = await runPing(opts, {
      signal: abort.signal,
      onAttempt: a => console.error(progressLine(a)),
    });
    const report = buildPingReport(opts, attempts, { startedAtMs, interrupted: abort.signal.aborted });
    emit(report, opts, formatPingReport);
    return report.summary.ok === report.summary.planned ? 0 : 1;
  } finally {
    process.off('SIGINT', onSigint);
  }
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main(process.argv.slice(2)).then(
    code => {
      process.exitCode = code;
    },
    error => {
      console.error(`error: ${error.message}`);
      process.exitCode = 1;
    },
  );
}
