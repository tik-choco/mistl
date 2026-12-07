// Minecraft Java Edition Server List Ping (handshake, status, ping/pong):
// packet building, incremental frame parsing, statistics and the recovery
// bookkeeping for scripts/minecraft-ping.mjs. No I/O, so
// scripts/minecraft-ping.test.mjs checks it without opening a socket.
//
// Frames are `VarInt length` + `VarInt packet id` + data. A VarInt is a
// 32-bit two's-complement integer in 1-5 bytes, 7 bits per byte, low bits
// first, with the high bit of each byte meaning "more bytes follow".

// Upper bound for one packet and for the bytes buffered while waiting for
// it. Status responses carry JSON and often a base64 server icon, so this
// is generous; anything larger is refused rather than buffered.
export const DEFAULT_MAX_BYTES = 256 * 1024;
const MAX_VARINT_BYTES = 5;
const MAX_HOST_BYTES = 255;

export const PACKET_STATUS = 0x00;
export const PACKET_PING = 0x01;

// `reason` is one of: 'malformed' (not valid protocol data) or 'too_large'
// (a declared length above the configured limit).
export class ProtocolError extends Error {
  constructor(reason, message) {
    super(message);
    this.name = 'ProtocolError';
    this.reason = reason;
  }
}

export function encodeVarInt(value) {
  if (!Number.isInteger(value) || value < -0x80000000 || value > 0x7fffffff) {
    throw new RangeError(`VarInt out of range: ${value}`);
  }
  let v = value >>> 0;
  const bytes = [];
  do {
    let b = v & 0x7f;
    v >>>= 7;
    if (v !== 0) b |= 0x80;
    bytes.push(b);
  } while (v !== 0);
  return Buffer.from(bytes);
}

// Returns `{ value, size }`, or null when `buf` ends before the VarInt does.
// Throws ProtocolError for a VarInt that would not fit in 32 bits.
export function decodeVarInt(buf, offset = 0) {
  let result = 0;
  for (let i = 0; i < MAX_VARINT_BYTES; i++) {
    if (offset + i >= buf.length) return null;
    const b = buf[offset + i];
    if (i === MAX_VARINT_BYTES - 1 && (b & 0xf0) !== 0) {
      throw new ProtocolError('malformed', 'VarInt is longer than 32 bits');
    }
    result |= (b & 0x7f) << (7 * i);
    if ((b & 0x80) === 0) return { value: result | 0, size: i + 1 };
  }
  throw new ProtocolError('malformed', 'VarInt is longer than 5 bytes');
}

export function encodeString(text) {
  const bytes = Buffer.from(String(text), 'utf8');
  return Buffer.concat([encodeVarInt(bytes.length), bytes]);
}

export function buildPacket(id, ...parts) {
  const body = Buffer.concat([encodeVarInt(id), ...parts]);
  return Buffer.concat([encodeVarInt(body.length), body]);
}

// Handshake with next state 1 (status). Protocol version -1 is the
// convention for "only asking for the server list entry".
export function handshakePacket({ host, port, protocolVersion = -1 }) {
  const hostBytes = Buffer.byteLength(String(host ?? ''), 'utf8');
  if (hostBytes === 0 || hostBytes > MAX_HOST_BYTES) {
    throw new RangeError('host must be 1-255 bytes');
  }
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    throw new RangeError('port must be 1-65535');
  }
  const portBytes = Buffer.alloc(2);
  portBytes.writeUInt16BE(port);
  return buildPacket(0x00, encodeVarInt(protocolVersion), encodeString(host), portBytes, encodeVarInt(1));
}

export function statusRequestPacket() {
  return buildPacket(PACKET_STATUS);
}

export function pingPacket(payload) {
  if (!Buffer.isBuffer(payload) || payload.length !== 8) {
    throw new RangeError('ping payload must be 8 bytes');
  }
  return buildPacket(PACKET_PING, payload);
}

// Reassembles frames from chunks of any size. `push` returns the packets
// completed so far as `{ id, data }`; partial frames stay buffered. A frame
// whose declared length exceeds `maxBytes` is refused as soon as its length
// prefix arrives, so the buffer never grows past the limit.
export class FrameReader {
  constructor({ maxBytes = DEFAULT_MAX_BYTES } = {}) {
    if (!Number.isInteger(maxBytes) || maxBytes < 1) {
      throw new RangeError('maxBytes must be a positive integer');
    }
    this.maxBytes = maxBytes;
    this.buf = Buffer.alloc(0);
  }

  push(chunk) {
    this.buf = this.buf.length === 0 ? Buffer.from(chunk) : Buffer.concat([this.buf, chunk]);
    const packets = [];
    for (;;) {
      const length = decodeVarInt(this.buf, 0);
      if (!length) break;
      if (length.value <= 0) {
        throw new ProtocolError('malformed', `invalid packet length ${length.value}`);
      }
      if (length.value > this.maxBytes) {
        throw new ProtocolError('too_large', `packet of ${length.value} bytes exceeds the limit`);
      }
      const end = length.size + length.value;
      if (this.buf.length < end) break;
      const body = this.buf.subarray(length.size, end);
      const id = decodeVarInt(body, 0);
      if (!id) throw new ProtocolError('malformed', 'packet id runs past the end of the packet');
      packets.push({ id: id.value, data: Buffer.from(body.subarray(id.size)) });
      this.buf = this.buf.subarray(end);
    }
    return packets;
  }

  get pendingBytes() {
    return this.buf.length;
  }
}

// Validates a status response and returns only its size. The JSON (server
// description, player names, icon) is parsed to check it is well formed and
// then dropped, so nothing from it can reach a report.
export function parseStatusResponse(packet) {
  if (packet.id !== PACKET_STATUS) {
    throw new ProtocolError('malformed', `expected status response, got packet 0x${hex(packet.id)}`);
  }
  const length = decodeVarInt(packet.data, 0);
  if (!length || length.value < 0 || length.size + length.value !== packet.data.length) {
    throw new ProtocolError('malformed', 'status string length does not match the packet');
  }
  let parsed;
  try {
    parsed = JSON.parse(packet.data.subarray(length.size).toString('utf8'));
  } catch {
    throw new ProtocolError('malformed', 'status response is not valid JSON');
  }
  if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
    throw new ProtocolError('malformed', 'status response is not a JSON object');
  }
  return { jsonBytes: length.value };
}

export function isPong(packet, payload) {
  return packet.id === PACKET_PING && packet.data.length === 8 && packet.data.equals(payload);
}

function hex(n) {
  return (n >>> 0).toString(16);
}

// -- statistics ---------------------------------------------------------

export const round2 = x => Math.round(x * 100) / 100;

// Nearest-rank percentile of an ascending array (p in 0-100].
export function percentile(sorted, p) {
  if (sorted.length === 0) return null;
  const rank = Math.ceil((p / 100) * sorted.length);
  return sorted[Math.min(sorted.length, Math.max(1, rank)) - 1];
}

// Middle value; the mean of the two middle values for an even count.
export function median(sorted) {
  if (sorted.length === 0) return null;
  const mid = sorted.length >> 1;
  return sorted.length % 2 === 1 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2;
}

export function describe(values) {
  const v = values.filter(Number.isFinite).sort((a, b) => a - b);
  if (v.length === 0) return { n: 0, median: null, p95: null, min: null, max: null };
  return {
    n: v.length,
    median: round2(median(v)),
    p95: round2(percentile(v, 95)),
    min: round2(v[0]),
    max: round2(v.at(-1)),
  };
}

export const METRICS = ['connect_ms', 'status_ms', 'ping_ms'];

// `attempts` are probe results with `outcome` 'ok' | 'failed' | 'timeout'.
// Every planned attempt stays in the success-rate denominator, including
// ones that never ran because the run was interrupted (`not_run`). Timing
// statistics use successful attempts only.
export function summarize(attempts, planned) {
  if (!Number.isInteger(planned) || planned < 0) throw new RangeError('planned must be >= 0');
  if (attempts.length > planned) throw new RangeError('more attempts than planned');
  const counts = { ok: 0, failed: 0, timeout: 0 };
  const reasons = {};
  for (const a of attempts) {
    if (!(a.outcome in counts)) throw new RangeError(`unknown outcome ${a.outcome}`);
    counts[a.outcome]++;
    if (a.outcome !== 'ok') {
      const reason = a.reason || a.outcome;
      reasons[reason] = (reasons[reason] || 0) + 1;
    }
  }
  const ok = attempts.filter(a => a.outcome === 'ok');
  const timings = {};
  for (const m of METRICS) timings[m] = describe(ok.map(a => a[m]));
  return {
    planned,
    attempted: attempts.length,
    ok: counts.ok,
    failed: counts.failed,
    timeout: counts.timeout,
    not_run: planned - attempts.length,
    success_rate: planned === 0 ? null : Math.round((counts.ok / planned) * 10000) / 10000,
    failure_reasons: reasons,
    ...timings,
  };
}

// -- recovery -------------------------------------------------------------
//
// Recovery mode probes repeatedly. Phases: 'waiting_up' until the first
// success, 'up' while probes succeed, 'down' from the first failure after a
// success, 'recovered' at the first success after that. Times are in ms on
// one monotonic clock; resolution is limited by the probe interval.

export function newRecovery() {
  return {
    phase: 'waiting_up',
    last_ok_at: null,
    last_ok_before_down: null,
    down_at: null,
    recovered_at: null,
    probes: { ok: 0, failed: 0, timeout: 0 },
  };
}

export function observeProbe(state, { outcome, started_at, ended_at }) {
  if (!(outcome in state.probes)) throw new RangeError(`unknown outcome ${outcome}`);
  state.probes[outcome]++;
  if (outcome === 'ok') {
    if (state.phase === 'waiting_up') state.phase = 'up';
    else if (state.phase === 'down') {
      state.phase = 'recovered';
      state.recovered_at = ended_at;
    }
    if (state.phase === 'up') state.last_ok_at = ended_at;
  } else if (state.phase === 'up') {
    state.phase = 'down';
    state.down_at = started_at;
    state.last_ok_before_down = state.last_ok_at;
  }
  return state;
}

export function isRecoveryFinished(state) {
  return state.phase === 'recovered';
}

// `recovery_ms`: from the start of the first failed probe to the end of the
// first successful one after it. `gap_ms`: from the end of the last success
// before the outage to that same point (an upper bound on the outage).
export function recoveryResult(state) {
  const outcome = {
    waiting_up: 'never_up',
    up: 'no_outage',
    down: 'not_recovered',
    recovered: 'recovered',
  }[state.phase];
  const recovered = state.phase === 'recovered';
  return {
    outcome,
    recovery_ms: recovered ? round2(state.recovered_at - state.down_at) : null,
    gap_ms: recovered ? round2(state.recovered_at - state.last_ok_before_down) : null,
    probes: { ...state.probes },
  };
}

// -- comparing two ping reports -------------------------------------------

export const SETTING_KEYS = ['count', 'interval_ms', 'timeout_ms', 'max_bytes', 'protocol_version'];

function assertPingReport(report, name) {
  if (!report || report.tool !== 'minecraft-ping' || report.mode !== 'ping' || !report.summary) {
    throw new TypeError(`${name} is not a minecraft-ping report in ping mode`);
  }
}

// Differences are `b - a`. `mismatched_settings` lists settings that differ,
// since results measured under different settings are not comparable.
export function compareReports(a, b) {
  assertPingReport(a, 'first report');
  assertPingReport(b, 'second report');
  const delta = (x, y) => (x == null || y == null ? null : round2(y - x));
  const metrics = {};
  for (const m of METRICS) {
    const x = a.summary[m] ?? {};
    const y = b.summary[m] ?? {};
    metrics[m] = {
      a_median: x.median ?? null,
      b_median: y.median ?? null,
      delta_median: delta(x.median, y.median),
      a_p95: x.p95 ?? null,
      b_p95: y.p95 ?? null,
      delta_p95: delta(x.p95, y.p95),
    };
  }
  return {
    a_label: a.label ?? null,
    b_label: b.label ?? null,
    mismatched_settings: SETTING_KEYS.filter(k => (a.settings ?? {})[k] !== (b.settings ?? {})[k]),
    success_rate: { a: a.summary.success_rate ?? null, b: b.summary.success_rate ?? null },
    metrics,
  };
}
