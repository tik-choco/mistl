// Pure statistics, socket-listing and report formatting for
// test-connect-eval.mjs. No daemon, no I/O.

export const METRICS = [
  ['daemon_on', 'cold start: both daemons network on'],
  ['first_connect', 'cold start: first connect (both peers online in room)'],
  ['first_message_one_two', 'cold start: first DM one->two'],
  ['first_message_two_one', 'cold start: first DM two->one'],
  ['first_message', 'cold start: first message, both directions'],
  ['graceful_from_on', 'reconnect graceful: from network on'],
  ['graceful_from_exit', 'reconnect graceful: from old process exit'],
  ['sigkill_from_on', 'reconnect SIGKILL: from network on'],
  ['sigkill_from_exit', 'reconnect SIGKILL: from old process exit'],
  ['network_toggle_from_on', 'reconnect network off/on: from network on'],
  ['network_toggle_from_exit', 'reconnect network off/on: from old process exit'],
];

export const NOT_EXECUTED = [
  'cross-machine on a LAN',
  'real NAT traversal / TURN',
  'public Nostr relays',
  'Web/Wasm SDK',
  'Unity SDK',
  'mixed SDK versions',
];

/** Nearest-rank percentile of an ascending array. */
const rank = (sorted, p) => sorted[Math.max(0, Math.ceil(p * sorted.length) - 1)];

export function stats(values) {
  if (!values.length) return { count: 0, min: null, median: null, p95: null, max: null };
  const s = [...values].sort((a, b) => a - b);
  const mid = s.length >> 1;
  return {
    count: s.length,
    min: s[0],
    median: s.length % 2 ? s[mid] : (s[mid - 1] + s[mid]) / 2,
    p95: rank(s, 0.95),
    max: s[s.length - 1],
  };
}

/** `samples`: [{ metric, ok, secs }]. A failure counts in N but not in the times. */
export function summarize(samples) {
  const out = {};
  for (const [key] of METRICS) {
    const all = samples.filter(s => s.metric === key);
    const ok = all.filter(s => s.ok);
    out[key] = { success: ok.length, total: all.length, secs: stats(ok.map(s => s.secs)) };
  }
  return out;
}

/** Messages: [{ delivered, latency_secs }]. */
export function messageSummary(messages) {
  const ok = messages.filter(m => m.delivered);
  return {
    sent: messages.length,
    delivered: ok.length,
    lost: messages.length - ok.length,
    latency_secs: stats(ok.map(m => m.latency_secs)),
  };
}

/** `host:port` as `ss` prints it -> host without brackets or interface suffix. */
export function hostOf(address) {
  const host = address.slice(0, address.lastIndexOf(':'));
  return host.replace(/^\[/, '').replace(/\]$/, '').replace(/%.*$/, '').replace(/\]$/, '');
}

/** Loopback, unspecified, or (when given) an address of this machine's own
 * interfaces: ICE without STUN pairs host candidates such as a LAN or bridge
 * address, and traffic to the host's own address stays on the host. */
export function isLocalOnly(host, hostAddresses = new Set()) {
  const h = host.toLowerCase().replace(/^::ffff:/, '');
  return h === '*' || h === '0.0.0.0' || h === '::' || h === '::1' || /^127\.\d+\.\d+\.\d+$/.test(h)
    || hostAddresses.has(h);
}

/** Parses `ss -tunapH` output, keeping sockets of `pids`. */
export function parseSs(text, pids) {
  const sockets = [];
  for (const line of text.split('\n')) {
    const f = line.trim().split(/\s+/);
    if (f.length < 7) continue;
    for (const m of f.slice(6).join(' ').matchAll(/pid=(\d+)/g)) {
      const pid = Number(m[1]);
      if (!pids.has(pid)) continue;
      sockets.push({ pid, proto: f[0], state: f[1], local: f[4], peer: f[5] });
      break;
    }
  }
  return sockets;
}

/** Sockets whose remote peer is not loopback, unspecified or this host. */
export const externalOf = (sockets, hostAddresses) =>
  sockets.filter(s => !isLocalOnly(hostOf(s.peer), hostAddresses));

const secs = v => (v === null ? '-' : v.toFixed(2));

export function formatMarkdown(report) {
  const e = report.environment;
  const iso = report.isolation;
  const lines = [
    '# mistl loopback connection evaluation',
    '',
    `- OS/arch: ${e.os} ${e.arch}; node ${e.node}`,
    `- mistl: ${e.mistl_head}${e.mistl_dirty ? ' (dirty)' : ' (clean)'}`,
    `- binary: ${e.binary} (mtime ${e.binary_mtime}; build commit ${e.binary_commit ?? 'unknown'}, dirty ${e.binary_dirty ?? 'unknown'})`,
    `- mistlib: ${e.mistlib_version}, describe ${e.mistlib_describe}, HEAD ${e.mistlib_head}, MISTLIB_REF ${e.mistlib_ref}`,
    `- topology: ${report.topology}`,
    `- options: trials ${report.options.trials}, messages ${report.options.messages} per direction, timeout ${report.options.timeout}s`,
    '',
    '| metric | success | min s | median s | p95 s | max s |',
    '|---|---|---|---|---|---|',
  ];
  for (const [key, label] of METRICS) {
    const m = report.metrics[key];
    lines.push(`| ${label} | ${m.success}/${m.total} | ${secs(m.secs.min)} | ${secs(m.secs.median)} | ${secs(m.secs.p95)} | ${secs(m.secs.max)} |`);
  }
  const msg = report.messages;
  lines.push('',
    `Messages: ${msg.delivered}/${msg.sent} delivered, ${msg.lost} lost; latency median ${secs(msg.latency_secs.median)}s, max ${secs(msg.latency_secs.max)}s`,
    '',
    !iso.performed ? `Isolation check: not performed (${iso.reason})`
      : `Isolation check: ${iso.passed ? 'PASS' : 'FAIL'} (${iso.samples} samples, ${iso.sockets_seen} distinct sockets)`,
    `external_connections: ${JSON.stringify(iso.external_connections)}`,
    'Isolation scope: connected TCP/UDP sockets of the owned daemons, peers on loopback or on this host\'s own interface addresses count as local. Unconnected UDP sockets (ICE/QUIC) show no peer in ss; with no STUN/TURN and a loopback-only signaling relay, ICE can only pair host candidates of this machine.',
    '',
    `Failures: ${report.failures.length}`,
    ...report.failures.map(f => `- trial ${f.trial}, ${f.phase}: ${f.reason}`),
    '',
    `not_executed: ${report.not_executed.join('; ')}`,
  );
  return lines.join('\n');
}
