// Offline checks for scripts/minecraft-ping.mjs and minecraft-ping-lib.mjs:
// VarInt and packet encoding, frame reassembly from split chunks, invalid
// lengths, statistics (including runs where every attempt fails), recovery
// bookkeeping, report contents and the probe state machine. The probe runs
// against an in-memory fake socket: nothing listens on or dials a port.
// Usage:
//   node --test scripts/minecraft-ping.test.mjs
import assert from 'node:assert/strict';
import { randomBytes } from 'node:crypto';
import { EventEmitter } from 'node:events';
import { test } from 'node:test';
import {
  FrameReader,
  ProtocolError,
  buildPacket,
  compareReports,
  decodeVarInt,
  describe,
  encodeString,
  encodeVarInt,
  handshakePacket,
  isPong,
  median,
  newRecovery,
  observeProbe,
  parseStatusResponse,
  percentile,
  pingPacket,
  recoveryResult,
  statusRequestPacket,
  summarize,
} from './minecraft-ping-lib.mjs';
import {
  UsageError,
  buildPingReport,
  buildRecoverReport,
  errorReason,
  formatComparison,
  formatPingReport,
  formatRecoverReport,
  parseArgs,
  probeOnce,
  runPing,
  runRecover,
  targetKind,
} from './minecraft-ping.mjs';

const hex = buf => Buffer.from(buf).toString('hex');
const randomText = () => `t${randomBytes(6).toString('hex')}`;
const statusPacket = json => buildPacket(0x00, encodeString(json));

// -- VarInt ---------------------------------------------------------------

test('VarInt encodes the protocol reference values', () => {
  const cases = [
    [0, '00'],
    [1, '01'],
    [127, '7f'],
    [128, '8001'],
    [255, 'ff01'],
    [25565, 'ddc701'],
    [2097151, 'ffff7f'],
    [2147483647, 'ffffffff07'],
    [-1, 'ffffffff0f'],
    [-2147483648, '8080808008'],
  ];
  for (const [value, bytes] of cases) {
    assert.equal(hex(encodeVarInt(value)), bytes, `encode ${value}`);
    assert.deepEqual(decodeVarInt(Buffer.from(bytes, 'hex')), { value, size: bytes.length / 2 }, `decode ${value}`);
  }
});

test('VarInt rejects values outside 32 bits and reports incomplete input', () => {
  assert.throws(() => encodeVarInt(2147483648), RangeError);
  assert.throws(() => encodeVarInt(-2147483649), RangeError);
  assert.throws(() => encodeVarInt(1.5), RangeError);
  assert.equal(decodeVarInt(Buffer.from('80', 'hex')), null);
  assert.equal(decodeVarInt(Buffer.from('ffffffff', 'hex')), null);
  assert.equal(decodeVarInt(Buffer.alloc(0)), null);
  assert.throws(() => decodeVarInt(Buffer.from('ffffffffff', 'hex')), ProtocolError);
  assert.throws(() => decodeVarInt(Buffer.from('ffffffff1f', 'hex')), ProtocolError);
  assert.deepEqual(decodeVarInt(Buffer.from('aa8001', 'hex'), 1), { value: 128, size: 2 });
});

// -- packets --------------------------------------------------------------

test('handshake, status request and ping packets have the expected bytes', () => {
  const handshake = handshakePacket({ host: 'localhost', port: 25565 });
  assert.equal(hex(handshake), `1300ffffffff0f09${hex(Buffer.from('localhost'))}63dd01`);
  assert.equal(hex(statusRequestPacket()), '0100');
  const payload = randomBytes(8);
  assert.equal(hex(pingPacket(payload)), `0901${hex(payload)}`);
  assert.equal(hex(handshakePacket({ host: 'localhost', port: 25565, protocolVersion: 767 }).subarray(2, 4)), 'ff05');
});

test('packet builders refuse invalid input', () => {
  assert.throws(() => handshakePacket({ host: '', port: 25565 }), RangeError);
  assert.throws(() => handshakePacket({ host: 'x'.repeat(256), port: 25565 }), RangeError);
  assert.throws(() => handshakePacket({ host: 'localhost', port: 0 }), RangeError);
  assert.throws(() => handshakePacket({ host: 'localhost', port: 65536 }), RangeError);
  assert.throws(() => pingPacket(Buffer.alloc(7)), RangeError);
});

// -- frame reassembly -----------------------------------------------------

test('frames split into single bytes are reassembled', () => {
  const payload = randomBytes(8);
  const json = JSON.stringify({ description: randomText(), version: { protocol: 1 } });
  const stream = Buffer.concat([statusPacket(json), pingPacket(payload)]);
  const reader = new FrameReader();
  const packets = [];
  for (const byte of stream) packets.push(...reader.push(Buffer.from([byte])));
  assert.equal(packets.length, 2);
  assert.equal(parseStatusResponse(packets[0]).jsonBytes, Buffer.byteLength(json));
  assert.ok(isPong(packets[1], payload));
  assert.equal(reader.pendingBytes, 0);
});

test('several frames in one chunk, and a frame split across chunks', () => {
  const reader = new FrameReader();
  const a = buildPacket(0x05, Buffer.from('aa', 'hex'));
  const b = buildPacket(0x06, Buffer.from('bbcc', 'hex'));
  const c = buildPacket(0x07, Buffer.alloc(300, 1));
  const all = Buffer.concat([a, b, c]);
  const first = reader.push(all.subarray(0, a.length + b.length + 2));
  assert.deepEqual(first.map(p => p.id), [5, 6]);
  assert.equal(reader.pendingBytes, 2);
  const rest = reader.push(all.subarray(a.length + b.length + 2));
  assert.equal(rest.length, 1);
  assert.equal(rest[0].id, 7);
  assert.equal(rest[0].data.length, 300);
});

test('invalid frame lengths are refused', () => {
  assert.throws(() => new FrameReader().push(Buffer.from('00', 'hex')), err => err.reason === 'malformed');
  assert.throws(() => new FrameReader().push(Buffer.from('ffffffff0f', 'hex')), err => err.reason === 'malformed');
  assert.throws(() => new FrameReader().push(Buffer.from('ffffffffff', 'hex')), err => err.reason === 'malformed');
  // The packet id itself runs past the end of a one-byte packet.
  assert.throws(() => new FrameReader().push(Buffer.from('0180', 'hex')), err => err.reason === 'malformed');
});

test('an oversized frame is refused as soon as its length arrives', () => {
  const reader = new FrameReader({ maxBytes: 100 });
  assert.throws(() => reader.push(encodeVarInt(101)), err => err instanceof ProtocolError && err.reason === 'too_large');
  const ok = new FrameReader({ maxBytes: 100 });
  assert.equal(ok.push(Buffer.concat([encodeVarInt(100), Buffer.alloc(50)])).length, 0);
  assert.throws(() => new FrameReader({ maxBytes: 0 }), RangeError);
});

test('status responses are validated and only their size is returned', () => {
  const secret = randomText();
  const json = JSON.stringify({ description: { text: secret }, players: { sample: [{ name: randomText() }] } });
  const result = parseStatusResponse({ id: 0, data: encodeString(json) });
  assert.deepEqual(result, { jsonBytes: Buffer.byteLength(json) });
  assert.ok(!JSON.stringify(result).includes(secret));

  const bad = data => () => parseStatusResponse({ id: 0, data });
  assert.throws(() => parseStatusResponse({ id: 1, data: encodeString('{}') }), ProtocolError);
  assert.throws(bad(Buffer.concat([encodeVarInt(10), Buffer.from('{}')])), ProtocolError);
  assert.throws(bad(Buffer.concat([encodeString('{}'), Buffer.from('x')])), ProtocolError);
  assert.throws(bad(encodeString('{"unterminated":')), ProtocolError);
  assert.throws(bad(encodeString('[1,2]')), ProtocolError);
  assert.throws(bad(encodeString('null')), ProtocolError);
  assert.throws(bad(Buffer.from('80', 'hex')), ProtocolError);
});

test('pong must echo the exact payload', () => {
  const payload = randomBytes(8);
  assert.ok(isPong({ id: 1, data: Buffer.from(payload) }, payload));
  assert.ok(!isPong({ id: 0, data: Buffer.from(payload) }, payload));
  assert.ok(!isPong({ id: 1, data: randomBytes(8) }, Buffer.alloc(8, 0xff)));
  assert.ok(!isPong({ id: 1, data: payload.subarray(0, 7) }, payload));
});

// -- statistics -----------------------------------------------------------

test('median and nearest-rank p95', () => {
  assert.equal(median([1, 2, 3]), 2);
  assert.equal(median([1, 2, 3, 4]), 2.5);
  assert.equal(median([]), null);
  const hundred = Array.from({ length: 100 }, (_, i) => i + 1);
  assert.equal(percentile(hundred, 95), 95);
  assert.equal(percentile([5], 95), 5);
  assert.equal(percentile([1, 2, 3, 4, 5, 6, 7, 8, 9, 10], 95), 10);
  assert.deepEqual(describe([3, 1, 2, NaN, null]), { n: 3, median: 2, p95: 3, min: 1, max: 3 });
});

const ok = (status, ping = status / 2) => ({ outcome: 'ok', reason: null, connect_ms: 1, status_ms: status, ping_ms: ping });
const fail = reason => ({ outcome: 'failed', reason, connect_ms: 1, status_ms: null, ping_ms: null });
const timeout = () => ({ outcome: 'timeout', reason: 'timeout', connect_ms: null, status_ms: null, ping_ms: null });

test('summary separates outcomes and keeps failures in the denominator', () => {
  const s = summarize([ok(10), ok(30), fail('refused'), timeout(), ok(20)], 6);
  assert.equal(s.planned, 6);
  assert.equal(s.attempted, 5);
  assert.equal(s.ok, 3);
  assert.equal(s.failed, 1);
  assert.equal(s.timeout, 1);
  assert.equal(s.not_run, 1);
  assert.equal(s.success_rate, 0.5);
  assert.deepEqual(s.failure_reasons, { refused: 1, timeout: 1 });
  assert.equal(s.status_ms.n, 3);
  assert.equal(s.status_ms.median, 20);
  assert.equal(s.status_ms.p95, 30);
  assert.equal(s.connect_ms.n, 3, 'timings come from successful attempts only');
});

test('summary of a run where every attempt failed', () => {
  const s = summarize([fail('refused'), fail('closed'), timeout()], 3);
  assert.equal(s.ok, 0);
  assert.equal(s.success_rate, 0);
  for (const m of ['connect_ms', 'status_ms', 'ping_ms']) {
    assert.deepEqual(s[m], { n: 0, median: null, p95: null, min: null, max: null });
  }
  const none = summarize([], 4);
  assert.equal(none.not_run, 4);
  assert.equal(none.success_rate, 0);
  assert.equal(summarize([], 0).success_rate, null);
  assert.throws(() => summarize([ok(1), ok(1)], 1), RangeError);
  assert.throws(() => summarize([{ outcome: 'maybe' }], 1), RangeError);
});

// -- recovery -------------------------------------------------------------

function track(seq) {
  const state = newRecovery();
  let t = 0;
  for (const outcome of seq) {
    observeProbe(state, { outcome, started_at: t, ended_at: t + 10 });
    t += 100;
  }
  return recoveryResult(state);
}

test('recovery tracking covers every outcome', () => {
  assert.equal(track(['failed', 'timeout']).outcome, 'never_up');
  assert.equal(track(['ok', 'ok']).outcome, 'no_outage');
  assert.equal(track(['ok', 'failed', 'timeout']).outcome, 'not_recovered');
  const r = track(['failed', 'ok', 'ok', 'failed', 'timeout', 'failed', 'ok']);
  assert.equal(r.outcome, 'recovered');
  // Down at the start of probe 4 (t=300), back at the end of probe 7 (t=610),
  // last success before the outage ended at t=210.
  assert.equal(r.recovery_ms, 310);
  assert.equal(r.gap_ms, 400);
  assert.deepEqual(r.probes, { ok: 3, failed: 3, timeout: 1 });
  assert.equal(track([]).recovery_ms, null);
});

// -- comparison -----------------------------------------------------------

const opts = (over = {}) => ({ ...parseArgs([]), ...over });

test('comparison reports differences and mismatched settings', () => {
  const a = buildPingReport(opts({ label: 'direct' }), []);
  a.summary = summarize([ok(10), ok(20)], 20);
  const b = buildPingReport(opts({ label: 'tunnel' }), [], {});
  b.summary = summarize([ok(40), ok(60), fail('closed')], 20);
  const cmp = compareReports(a, b);
  assert.deepEqual(cmp.mismatched_settings, []);
  assert.equal(cmp.metrics.status_ms.delta_median, 35);
  assert.equal(cmp.success_rate.a, 0.1);
  assert.match(formatComparison(cmp), /direct -> tunnel/);

  const c = buildPingReport(opts({ timeoutMs: 1000 }), [], {});
  assert.deepEqual(compareReports(a, c).mismatched_settings, ['timeout_ms']);
  assert.match(formatComparison(compareReports(a, c)), /not comparable/);
  const empty = compareReports(c, c);
  assert.equal(empty.metrics.ping_ms.delta_median, null);
  assert.throws(() => compareReports({}, a), TypeError);
  assert.throws(() => compareReports(a, buildRecoverReport(opts({ mode: 'recover' }), newRecovery())), TypeError);
});

// -- arguments --------------------------------------------------------------

test('argument parsing, defaults and validation', () => {
  const d = parseArgs([]);
  assert.equal(d.host, '127.0.0.1');
  assert.equal(d.port, 25565);
  assert.equal(d.mode, 'ping');
  assert.equal(d.intervalMs, 1000);
  assert.equal(d.timeoutMs, 5000);
  const r = parseArgs(['--recover']);
  assert.equal(r.mode, 'recover');
  assert.equal(r.intervalMs, 500);
  assert.equal(r.timeoutMs, 3000);
  const c = parseArgs(['--port', '25566', '--count', '5', '--label', 'tunnel', '--json', '--protocol-version', '-1']);
  assert.equal(c.port, 25566);
  assert.equal(c.count, 5);
  assert.equal(c.label, 'tunnel');
  assert.equal(c.json, true);
  assert.deepEqual(parseArgs(['--compare', 'a.json', 'b.json']).compare, ['a.json', 'b.json']);
  for (const bad of [
    ['--port', '0'],
    ['--port', '65536'],
    ['--port', 'x'],
    ['--count', '0'],
    ['--timeout-ms', '1.5'],
    ['--protocol-version', '-2'],
    ['--label', 'has space'],
    ['--label', 'x'.repeat(33)],
    ['--host', ''],
    ['--host'],
    ['--compare', 'only-one.json'],
    ['--unknown'],
  ]) {
    assert.throws(() => parseArgs(bad), UsageError, bad.join(' '));
  }
});

test('error codes map to reasons without addresses', () => {
  assert.equal(errorReason({ code: 'ECONNREFUSED' }), 'refused');
  assert.equal(errorReason({ code: 'ECONNRESET' }), 'reset');
  assert.equal(errorReason({ code: 'EHOSTUNREACH' }), 'unreachable');
  assert.equal(errorReason({ code: 'ENOTFOUND' }), 'dns');
  assert.equal(errorReason({ code: 'ETIMEDOUT' }), 'os_timeout');
  assert.equal(errorReason(new Error('anything')), 'error');
  assert.equal(errorReason(undefined), 'error');
});

test('target kind hides the host', () => {
  assert.equal(targetKind('127.0.0.1'), 'loopback');
  assert.equal(targetKind('localhost'), 'loopback');
  assert.equal(targetKind('::1'), 'loopback');
  assert.equal(targetKind('[::1]'), 'loopback');
  assert.equal(targetKind(`${randomText()}.invalid`), 'remote');
});

// -- probe against a fake socket ------------------------------------------

class FakeSocket extends EventEmitter {
  constructor(server) {
    super();
    this.server = server;
    this.writes = 0;
    this.destroyed = false;
  }
  setNoDelay() {}
  write(buf) {
    const n = this.writes++;
    const data = Buffer.from(buf);
    setImmediate(() => {
      if (!this.destroyed) this.server(this, data, n);
    });
    return true;
  }
  destroy() {
    if (this.destroyed) return;
    this.destroyed = true;
    setImmediate(() => this.emit('close'));
  }
}

function fakeConnect(server, { connectError } = {}) {
  const sockets = [];
  const connect = () => {
    const socket = new FakeSocket(server);
    sockets.push(socket);
    setImmediate(() => (connectError ? socket.emit('error', connectError) : socket.emit('connect')));
    return socket;
  };
  return { connect, sockets };
}

// Answers like a server: the status JSON in `chunk`-byte pieces, then the pong.
function goodServer({ json = '{"version":{"protocol":1}}', chunk = 1, pong = data => data } = {}) {
  return (socket, data, n) => {
    if (n === 0) {
      const packets = new FrameReader().push(data);
      assert.deepEqual(packets.map(p => p.id), [0, 0], 'handshake then status request');
      const reply = statusPacket(json);
      for (let i = 0; i < reply.length; i += chunk) socket.emit('data', reply.subarray(i, i + chunk));
    } else if (n === 1) {
      socket.emit('data', pong(data));
    }
  };
}

const probe = (connect, over = {}) =>
  probeOnce({ host: 'localhost', port: 25565, timeoutMs: 500, connect, ...over });

test('a successful probe records all three timings', async () => {
  const { connect, sockets } = fakeConnect(goodServer({ chunk: 1 }));
  const a = await probe(connect);
  assert.equal(a.outcome, 'ok');
  assert.equal(a.stage, null);
  for (const m of ['connect_ms', 'status_ms', 'ping_ms']) assert.ok(a[m] >= 0, m);
  assert.equal(a.response_bytes, Buffer.byteLength('{"version":{"protocol":1}}'));
  assert.ok(sockets[0].destroyed, 'socket closed after the pong');
});

test('a response cut off midway ends the probe as closed', async () => {
  const { connect } = fakeConnect((socket, data, n) => {
    if (n === 0) {
      const reply = statusPacket('{"a":1}');
      socket.emit('data', reply.subarray(0, 4));
      socket.emit('end');
    }
  });
  const a = await probe(connect);
  assert.equal(a.outcome, 'failed');
  assert.equal(a.reason, 'closed');
  assert.equal(a.stage, 'status');
});

test('malformed, oversized and wrong replies fail safely', async () => {
  const garbage = await probe(fakeConnect((s, d, n) => n === 0 && s.emit('data', Buffer.from('00ff', 'hex'))).connect);
  assert.equal(garbage.reason, 'malformed');

  const notJson = await probe(fakeConnect((s, d, n) => n === 0 && s.emit('data', statusPacket('not json'))).connect);
  assert.equal(notJson.reason, 'malformed');

  const big = await probe(
    fakeConnect((s, d, n) => n === 0 && s.emit('data', encodeVarInt(1_000_000))).connect,
    { maxBytes: 1024 },
  );
  assert.equal(big.outcome, 'failed');
  assert.equal(big.reason, 'too_large');

  const wrongPong = await probe(fakeConnect(goodServer({ pong: () => pingPacket(Buffer.alloc(8)) })).connect, {
    payload: Buffer.alloc(8, 7),
  });
  assert.equal(wrongPong.reason, 'malformed');
  assert.equal(wrongPong.stage, 'ping');
});

test('a silent server times out', async () => {
  const a = await probe(fakeConnect(() => {}).connect, { timeoutMs: 30 });
  assert.equal(a.outcome, 'timeout');
  assert.equal(a.stage, 'status');
  assert.ok(a.connect_ms >= 0);
});

test('connection errors are classified by code', async () => {
  const refused = Object.assign(new Error('refused'), { code: 'ECONNREFUSED' });
  const a = await probe(fakeConnect(() => {}, { connectError: refused }).connect);
  assert.equal(a.outcome, 'failed');
  assert.equal(a.reason, 'refused');
  assert.equal(a.stage, 'connect');
  const thrown = await probe(() => {
    throw Object.assign(new Error('x'), { code: 'ENOTFOUND' });
  });
  assert.equal(thrown.reason, 'dns');
});

test('reports carry no host, description or player names', async () => {
  const description = randomText();
  const player = randomText();
  const host = `${randomText()}.invalid`;
  const json = JSON.stringify({ description: { text: description }, players: { sample: [{ name: player, id: randomText() }] } });
  const { connect } = fakeConnect(goodServer({ json, chunk: 7 }));
  const o = opts({ host, count: 3, intervalMs: 0, label: 'tunnel' });
  const attempts = await runPing(o, { probe: p => probeOnce({ ...p, connect }) });
  const report = buildPingReport(o, attempts);
  const text = JSON.stringify(report);
  for (const secret of [description, player, host]) assert.ok(!text.includes(secret), 'report leaks a value');
  assert.equal(report.summary.ok, 3);
  assert.deepEqual(report.target, { kind: 'remote', port: 25565 });
  assert.deepEqual(Object.keys(report.attempts[0]).sort(), [
    'connect_ms', 'index', 'outcome', 'ping_ms', 'reason', 'response_bytes', 'stage', 'status_ms',
  ]);
  assert.match(formatPingReport(report), /success 100\.0%/);
});

// -- run loops ------------------------------------------------------------

test('an interrupted ping run counts the remaining attempts as not run', async () => {
  const abort = new AbortController();
  let calls = 0;
  const fakeProbe = async () => {
    calls++;
    if (calls === 2) abort.abort();
    return calls === 1 ? ok(5) : fail('reset');
  };
  const o = opts({ count: 5, intervalMs: 0 });
  const attempts = await runPing(o, { probe: fakeProbe, signal: abort.signal });
  assert.equal(attempts.length, 2);
  const report = buildPingReport(o, attempts, { interrupted: true });
  assert.equal(report.summary.not_run, 3);
  assert.equal(report.summary.success_rate, 0.2);
  assert.match(formatPingReport(report), /interrupted/);
});

test('recover run stops at recovery and gives up after the wait limit', async () => {
  let clock = 0;
  const now = () => clock;
  const seq = ['ok', 'failed', 'timeout', 'ok', 'ok'];
  let i = 0;
  const fakeProbe = async () => {
    const outcome = seq[i++];
    const started_at = clock;
    clock += 10;
    return { outcome, reason: outcome === 'ok' ? null : outcome, started_at, ended_at: clock };
  };
  const wait = async ms => {
    clock += ms;
  };
  const o = opts({ mode: 'recover', intervalMs: 100, maxWaitMs: 10_000 });
  const state = await runRecover(o, { probe: fakeProbe, wait, now });
  assert.equal(i, 4, 'stops at the first success after the outage');
  const report = buildRecoverReport(o, state);
  assert.equal(report.result.outcome, 'recovered');
  assert.equal(report.result.recovery_ms, 230);
  assert.match(formatRecoverReport(report), /answered again/);

  clock = 0;
  const never = await runRecover({ ...o, maxWaitMs: 1000 }, {
    probe: async () => ({ outcome: 'failed', reason: 'refused', started_at: clock, ended_at: (clock += 10) }),
    wait,
    now,
  });
  assert.equal(recoveryResult(never).outcome, 'never_up');
});
