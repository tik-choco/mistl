// Loopback-only live connection evaluation: first connection, DM delivery and
// reconnection between two isolated daemons. The only signaling server is the
// embedded Nostr relay of a third daemon ("relay") on 127.0.0.1; no STUN/TURN,
// no public relays, no update checks. Usage:
//   node scripts/test-connect-eval.mjs [--bin PATH] [--trials N] [--messages M]
//     [--timeout SECS] [--json PATH] [--keep]
// Exit status is nonzero on any failed measurement or isolation violation.
import assert from 'node:assert/strict';
import { spawn, execFile, execFileSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, readdirSync, statSync, rmSync, openSync, closeSync } from 'node:fs';
import { tmpdir, platform, release, arch, networkInterfaces } from 'node:os';
import { createServer, connect } from 'node:net';
import { randomBytes } from 'node:crypto';
import { promisify, parseArgs } from 'node:util';
import path from 'node:path';
import { NOT_EXECUTED, summarize, messageSummary, parseSs, externalOf, formatMarkdown } from './connect-eval-report.mjs';

const { values: opt } = parseArgs({ options: {
  bin: { type: 'string' }, trials: { type: 'string', default: '5' }, messages: { type: 'string', default: '10' },
  timeout: { type: 'string', default: '60' }, json: { type: 'string' }, keep: { type: 'boolean', default: false },
} });
const positive = name => {
  const n = Number(opt[name]);
  if (!Number.isInteger(n) || n < 1) throw new Error(`--${name} must be a positive integer`);
  return n;
};
const TRIALS = positive('trials'), MESSAGES = positive('messages'), TIMEOUT = positive('timeout');
const bin = path.resolve(opt.bin || `target/debug/mistl${process.platform === 'win32' ? '.exe' : ''}`);
const repo = path.resolve(path.dirname(new URL(import.meta.url).pathname), '..');
const run = promisify(execFile);
const sleep = ms => new Promise(r => setTimeout(r, ms));
const started = Date.now();
const log = msg => console.error(`[${((Date.now() - started) / 1000).toFixed(1)}s] ${msg}`);
const since = t => (Date.now() - t) / 1000;
// MISTL_* from the caller's shell must not redirect these daemons.
const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !k.startsWith('MISTL_')));

async function waitFor(what, fn, deadline, every = 200) {
  let last;
  while (Date.now() < deadline) {
    try { const v = await fn(); if (v) return v; } catch (e) { last = e; }
    await sleep(every);
  }
  throw new Error(`timed out waiting for ${what}${last ? `: ${last.message}` : ''}`);
}
const within = () => Date.now() + TIMEOUT * 1000;

async function freePort() {
  const server = createServer();
  await new Promise((resolve, reject) => server.once('error', reject).listen(0, '127.0.0.1', resolve));
  const { port } = server.address();
  await new Promise(r => server.close(r));
  return port;
}

// --- Owned processes. A process is ours only if its command line names one of
// the temporary state directories created by this run.
const roots = new Set();
const seenPids = new Set();
function ownedPids() {
  if (process.platform !== 'linux') return new Set(seenPids);
  const out = new Set();
  for (const entry of readdirSync('/proc')) {
    if (!/^\d+$/.test(entry)) continue;
    let argv;
    try { argv = readFileSync(`/proc/${entry}/cmdline`, 'utf8').split('\0'); } catch { continue; }
    if (argv.some(a => roots.has(a))) { out.add(Number(entry)); seenPids.add(Number(entry)); }
  }
  return out;
}
const alive = pid => { try { process.kill(pid, 0); return true; } catch { return false; } };
const stopped = pid => waitFor(`owned process ${pid} to exit`, () => !alive(pid), Date.now() + 15000, 50);

// --- Isolation sampling (Linux).
const isolation = { performed: process.platform === 'linux', reason: process.platform === 'linux' ? null : 'needs Linux ss', samples: 0 };
const socketsSeen = new Set();
const hostAddresses = new Set(Object.values(networkInterfaces()).flat().map(a => a.address.toLowerCase().replace(/%.*$/, '')));
const external = new Map();
let sampling = Promise.resolve();
function sample() {
  if (!isolation.performed) return sampling;
  sampling = sampling.then(async () => {
    const pids = ownedPids();
    if (!pids.size) return;
    const { stdout } = await run('ss', ['-tunapH'], { maxBuffer: 32 * 1024 * 1024 });
    const sockets = parseSs(stdout, pids);
    isolation.samples++;
    for (const s of sockets) socketsSeen.add(`${s.pid} ${s.proto} ${s.local} ${s.peer}`);
    for (const s of externalOf(sockets, hostAddresses)) external.set(`${s.pid} ${s.proto} ${s.peer}`, s);
  }).catch(e => { isolation.performed = false; isolation.reason = `ss failed: ${e.message}`; });
  return sampling;
}

class Node {
  constructor(root, name) { this.root = root; this.name = name; }
  async cli(args, timeout = 15000) {
    try {
      const { stdout } = await run(bin, ['--state-dir', this.root, '--instance', this.name, '--no-tray', ...args], { env, timeout, windowsHide: true });
      return JSON.parse(stdout);
    } catch (e) {
      throw new Error(`${this.name} ${args.join(' ')}: ${(e.stderr || e.message).replace(/token=[^\s&"]+/g, 'token=***')}`);
    }
  }
  start() {
    const out = opt.keep ? openSync(path.join(this.root, `${this.name}.log`), 'a') : 'ignore';
    const child = spawn(bin, ['--state-dir', this.root, '--instance', this.name, '--no-tray', 'daemon', 'run'], { env, windowsHide: true, stdio: ['ignore', out, out] });
    child.on('error', e => log(`${this.name}: spawn failed: ${e.message}`));
    child.unref();
    if (child.pid) seenPids.add(child.pid);
    if (opt.keep) closeSync(out);
  }
  async daemonStatus() {
    const s = await this.cli(['daemon', 'status']);
    seenPids.add(s.pid);
    return s;
  }
  async refresh() {
    this.status = await this.daemonStatus();
    const login = await fetch(this.status.dashboard, { redirect: 'manual', signal: AbortSignal.timeout(5000) });
    assert.equal(login.status, 303, `${this.name}: login exchange`);
    this.cookie = login.headers.get('set-cookie').split(';')[0];
    this.identity = `${this.status.build.instance_id}/${this.status.build.build_id}`;
    this.base = this.status.dashboard;
  }
  async call(cmd, args = {}) {
    const r = await fetch(new URL('/api/call', this.base), {
      method: 'POST',
      headers: { 'x-mistl-ui': '1', 'x-mistl-instance': this.identity, cookie: this.cookie, 'content-type': 'application/json' },
      body: JSON.stringify({ cmd, args }),
      signal: AbortSignal.timeout(10000),
    });
    const body = await r.json();
    if (!body.ok) throw new Error(`${this.name} ${cmd}: ${body.error}`);
    return body.data;
  }
  /** Waits for a daemon other than `notPid` with the wanted network state. */
  async await_(state, notPid, deadline) {
    await waitFor(`${this.name} network ${state}`, async () => {
      const s = await this.daemonStatus();
      return s.pid !== notPid && s.network.state === state;
    }, deadline);
    await waitFor(`${this.name} dashboard`, async () => { await this.refresh(); return true; }, deadline);
  }
}

/** Writes a partial config before the first start, then checks that the daemon
 * (still offline) reads it as intended before anything is turned on. */
async function prepare(node, { relayPort, nostrEnabled, tunnelRoom }) {
  const relayUrl = `ws://127.0.0.1:${relayPort}`;
  const [ui, api, web, rtsp] = [await freePort(), await freePort(), await freePort(), await freePort()];
  const toml = [
    '[update]', 'auto_check = false', 'auto_apply = false', 'auto_restart = false',
    '[ui]', 'enabled = true', `listen = "127.0.0.1:${ui}"`,
    '[ai]', `api_listen = "127.0.0.1:${api}"`,
    '[web]', 'enabled = false', `listen = "127.0.0.1:${web}"`,
    '[stream]', `rtsp_url = "rtsp://127.0.0.1:${rtsp}/stream"`,
    '[network]', `signaling_relays = ["${relayUrl}"]`, 'ice_servers = []',
    '[nostr]', `enabled = ${nostrEnabled}`, `listen = "127.0.0.1:${nostrEnabled ? relayPort : await freePort()}"`,
    'rooms = []', 'signaling_bridge = false', 'upstreams = []', 'bridge_relays = []',
    ...(tunnelRoom ? ['[tunnel]', 'enabled = true', `room_id = "${tunnelRoom}"`] : []),
    '',
  ].join('\n');
  // The channel directory depends on how the binary was built.
  for (const channel of ['dev', 'beta', 'stable']) {
    const dir = path.join(node.root, channel, node.name, 'config');
    mkdirSync(dir, { recursive: true, mode: 0o700 });
    writeFileSync(path.join(dir, 'config.toml'), toml, { mode: 0o600 });
  }
  node.start();
  await waitFor(`${node.name} daemon up`, async () => { await node.refresh(); return true; }, Date.now() + 30000);
  assert.equal(node.status.network.state, 'off', `${node.name}: network must start off`);
  const shown = await node.call('config.show');
  assert.deepEqual(shown.network.signaling_relays, [relayUrl], `${node.name}: signaling relay not applied`);
  assert.deepEqual(shown.network.ice_servers, [], `${node.name}: ice_servers not applied`);
  assert.equal(shown.update.auto_check, false, `${node.name}: update check not disabled`);
  assert.deepEqual(shown.nostr.rooms, []);
  assert.equal(shown.nostr.signaling_bridge, false);
}

async function networkOn(node, deadline) {
  const before = node.status.pid;
  const r = await node.cli(['network', 'on'], 70000);
  assert.ok(['on', 'restarting'].includes(r.state), `network on: ${r.state}`);
  await node.await_('on', before, deadline);
}

const tcpOpen = port => new Promise(resolve => {
  const s = connect(port, '127.0.0.1');
  s.once('connect', () => { s.destroy(); resolve(true); });
  s.once('error', () => resolve(false));
});

const history = async (n, did) => (await n.call('dm.history', { did })).messages;

// A DM is sent once by mistl: resend until one gets through.
async function deliver(from, to, label, deadline, t) {
  let attempt = 0, lastError = '';
  while (Date.now() < deadline) {
    attempt++;
    const text = `${label} ${from.name}->${to.name} #${attempt} ${randomBytes(3).toString('hex')}`;
    try {
      const sent = (await from.call('dm.send', { did: to.did, text })).message;
      const wait = Math.min(Date.now() + 5000, deadline);
      await waitFor('receive', async () => (await history(to, from.did)).some(m => m.text === text), wait, 100);
      await waitFor('delivered', async () => (await history(from, to.did)).some(m => m.id === sent.id && m.status === 'delivered'), wait, 100);
      return { secs: since(t), attempt };
    } catch (e) {
      lastError = e.message;
      await sleep(500);
    }
  }
  throw new Error(`no DM ${from.name}->${to.name} delivered in ${TIMEOUT}s (${attempt} attempts; last: ${lastError})`);
}

async function exchange(from, to, label) {
  const deadline = within();
  const sent = [];
  for (let i = 0; i < MESSAGES && Date.now() < deadline; i++) {
    const text = `${label} ${from.name} ${i} ${randomBytes(3).toString('hex')}`;
    const at = Date.now();
    try { sent.push({ text, at, id: (await from.call('dm.send', { did: to.did, text })).message.id }); }
    catch (e) { sent.push({ text, at, error: e.message }); }
  }
  const pending = new Set(sent.filter(m => m.id !== undefined));
  while (pending.size && Date.now() < deadline) {
    try {
      const received = new Set((await history(to, from.did)).map(m => m.text));
      const done = new Set((await history(from, to.did)).filter(m => m.status === 'delivered').map(m => m.id));
      for (const m of pending) if (received.has(m.text) && done.has(m.id)) { m.latency = since(m.at); pending.delete(m); }
    } catch { /* retried until the deadline */ }
    await sleep(50);
  }
  const result = sent.map(m => ({ direction: `${from.name}->${to.name}`, delivered: m.latency !== undefined, latency_secs: m.latency, error: m.error }));
  while (result.length < MESSAGES) result.push({ direction: `${from.name}->${to.name}`, delivered: false, error: 'not sent before timeout' });
  return result;
}

const samples = [], messages = [], failures = [], trials = [];
const ok = (metric, secs, extra = {}) => samples.push({ metric, ok: true, secs, ...extra });
function fail(trial, phase, metrics, error) {
  for (const metric of metrics) samples.push({ metric, ok: false, trial });
  failures.push({ trial, phase, reason: error.message.trim() });
  log(`trial ${trial} ${phase} FAIL: ${error.message.trim()}`);
}

/** Stops every daemon of `root`; signals only processes whose command line names it. */
async function teardown(root, nodes) {
  for (const n of nodes) { try { await n.cli(['daemon', 'stop']); } catch {} }
  const mine = () => {
    if (process.platform !== 'linux') return [];
    return [...ownedPids()].filter(pid => {
      try { return readFileSync(`/proc/${pid}/cmdline`, 'utf8').split('\0').includes(root); } catch { return false; }
    });
  };
  for (const signal of [null, 'SIGTERM', 'SIGKILL']) {
    if (signal) for (const pid of mine()) { try { process.kill(pid, signal); } catch {} }
    try { await waitFor('daemons to exit', () => !mine().length, Date.now() + 8000, 100); return; } catch {}
  }
  log(`WARNING: processes still running for ${root}: ${mine().join(', ')}`);
}

function newRoot() {
  const root = mkdtempSync(path.join(tmpdir(), 'mistl-connect-eval-'));
  roots.add(root);
  return root;
}
function removeRoot(root) {
  if (opt.keep) return log(`kept state: ${root}`);
  if (path.dirname(root) === path.resolve(tmpdir()) && path.basename(root).startsWith('mistl-connect-eval-'))
    rmSync(root, { recursive: true, force: true });
}

async function reconnectCase(trial, one, two, name, restart) {
  const metrics = [`${name}_from_on`, `${name}_from_exit`];
  try {
    // A previous failed case may have left "two" down or off.
    let status;
    try { status = await two.daemonStatus(); } catch { two.start(); }
    if (status?.network.state === 'off') await two.cli(['network', 'on'], 70000);
    await two.await_('on', undefined, within());
    await deliver(one, two, `pre-${name}`, within(), Date.now());
    await deliver(two, one, `pre-${name}`, within(), Date.now());
    await sample();

    const { exitedAt, onAt } = await restart(two);
    assert.equal((await two.call('key.did')).did, two.did, 'identity is reused');
    const deadline = onAt + TIMEOUT * 1000;
    const [a, b] = await Promise.all([
      deliver(one, two, name, deadline, onAt),
      deliver(two, one, name, deadline, onAt),
    ]);
    const fromOn = Math.max(a.secs, b.secs);
    const attempts = { one_two: a.attempt, two_one: b.attempt };
    ok(metrics[0], fromOn, { trial, attempts });
    ok(metrics[1], fromOn + (onAt - exitedAt) / 1000, { trial, attempts });
    log(`trial ${trial} ${name}: ${fromOn.toFixed(2)}s after on (attempts ${a.attempt}/${b.attempt})`);
  } catch (e) {
    fail(trial, `reconnect ${name}`, metrics, e);
  }
  await sample();
}

const restartBy = stop => async two => {
  const before = two.status.pid;
  await stop(two, before);
  await stopped(before);
  const exitedAt = Date.now();
  two.start();
  await two.await_('on', before, within());
  return { exitedAt, onAt: Date.now() };
};
const CASES = [
  ['graceful', restartBy(two => two.cli(['daemon', 'stop']))],
  ['sigkill', restartBy((two, pid) => {
    assert.ok(ownedPids().has(pid), `refusing to signal unowned pid ${pid}`);
    process.kill(pid, 'SIGKILL');
  })],
  ['network_toggle', async two => {
    const before = two.status.pid;
    await two.cli(['network', 'off']);
    await two.await_('off', before, within());
    await stopped(before);
    const exitedAt = Date.now();
    await networkOn(two, within());
    return { exitedAt, onAt: Date.now() };
  }],
];

async function runTrial(trial, relayPort) {
  const root = newRoot();
  const one = new Node(root, 'one'), two = new Node(root, 'two');
  const room = 'eval' + randomBytes(6).toString('hex');
  const record = { trial, room };
  trials.push(record);
  try {
    for (const n of [one, two]) {
      await prepare(n, { relayPort, nostrEnabled: false, tunnelRoom: room });
      n.did = (await n.call('key.did')).did;
    }
    const t0 = Date.now(), deadline = t0 + TIMEOUT * 1000;
    const cold = ['daemon_on', 'first_connect', 'first_message_one_two', 'first_message_two_one', 'first_message'];
    try {
      await Promise.all([networkOn(one, deadline), networkOn(two, deadline)]);
      ok('daemon_on', since(t0), { trial });
    } catch (e) {
      fail(trial, 'network on', cold, e);
      return;
    }
    await sample();
    const online = (n, other) => async () => {
      const p = (await n.call('peers.ls')).peers.find(x => x.did === other.did);
      return p?.online && p.rooms.includes(room);
    };
    const [connected, ab, ba] = await Promise.allSettled([
      waitFor('both peers online', async () => (await online(one, two)()) && (await online(two, one)()), deadline)
        .then(() => since(t0)),
      deliver(one, two, 'first', deadline, t0),
      deliver(two, one, 'first', deadline, t0),
    ]);
    if (connected.status === 'fulfilled') ok('first_connect', connected.value, { trial });
    else fail(trial, 'first connect', ['first_connect'], connected.reason);
    for (const [result, metric] of [[ab, 'first_message_one_two'], [ba, 'first_message_two_one']]) {
      if (result.status === 'fulfilled') ok(metric, result.value.secs, { trial, attempts: result.value.attempt });
      else fail(trial, metric, [metric], result.reason);
    }
    if (ab.status === 'fulfilled' && ba.status === 'fulfilled') ok('first_message', Math.max(ab.value.secs, ba.value.secs), { trial });
    else samples.push({ metric: 'first_message', ok: false, trial });
    log(`trial ${trial} first connect ${connected.value?.toFixed(2) ?? 'FAIL'}s, DMs ${ab.value?.secs.toFixed(2) ?? 'FAIL'}s / ${ba.value?.secs.toFixed(2) ?? 'FAIL'}s`);
    await sample();

    const batch = (await Promise.all([exchange(one, two, 'msg'), exchange(two, one, 'msg')])).flat();
    messages.push(...batch.map(m => ({ trial, ...m })));
    const lost = batch.filter(m => !m.delivered);
    if (lost.length) fail(trial, 'message exchange', [], new Error(`${lost.length}/${batch.length} lost (${lost[0].error ?? 'not delivered in time'})`));
    await sample();

    for (const [name, restart] of CASES) await reconnectCase(trial, one, two, name, restart);
  } catch (e) {
    // Daemons that cannot start at all end the run.
    record.aborted = e.message;
    throw e;
  } finally {
    await sample();
    await teardown(root, [one, two]);
    removeRoot(root);
  }
}

function gitText(args, cwd = repo) {
  try { return execFileSync('git', args, { cwd, encoding: 'utf8' }).trim(); } catch { return 'unknown'; }
}
function fileMatch(file, pattern) {
  try { return readFileSync(path.join(repo, file), 'utf8').match(pattern)?.[1] ?? 'unknown'; } catch { return 'unknown'; }
}
const mistlibSrc = path.join(repo, '.mistlib-src');
const environment = {
  os: `${platform()} ${release()}`, arch: arch(), node: process.version,
  mistl_head: gitText(['rev-parse', 'HEAD']),
  mistl_dirty: gitText(['status', '--porcelain']) !== '',
  binary: bin, binary_mtime: statSync(bin).mtime.toISOString(),
  mistlib_version: fileMatch('.mistlib-src/mistlib-core/Cargo.toml', /^version\s*=\s*"([^"]+)"/m),
  mistlib_describe: gitText(['describe', '--tags', '--always'], mistlibSrc),
  mistlib_head: gitText(['rev-parse', 'HEAD'], mistlibSrc),
  mistlib_ref: fileMatch('.env', /^MISTLIB_REF=(.*)$/m),
};

let fatal = null, relayRoot, relay, sampler, cleaning = false;
for (const signal of ['SIGINT', 'SIGTERM']) process.on(signal, () => {
  if (cleaning) return;
  cleaning = true;
  Promise.all([...roots].map(root => teardown(root, ['relay', 'one', 'two'].map(n => new Node(root, n)))))
    .finally(() => process.exit(130));
});
try {
  log(`binary ${bin}`);
  relayRoot = newRoot();
  relay = new Node(relayRoot, 'relay');
  const relayPort = await freePort();
  await prepare(relay, { relayPort, nostrEnabled: true });
  environment.binary_commit = relay.status.build.commit;
  environment.binary_dirty = relay.status.build.dirty;
  sampler = setInterval(sample, 2000);
  await networkOn(relay, within());
  await waitFor(`embedded relay on port ${relayPort}`, () => tcpOpen(relayPort), within());
  log(`embedded relay up on ws://127.0.0.1:${relayPort}`);
  await sample();
  for (let trial = 1; trial <= TRIALS; trial++) await runTrial(trial, relayPort);
} catch (e) {
  fatal = e;
  log(`FATAL: ${e.stack || e}`);
} finally {
  clearInterval(sampler);
  await sample();
  if (relayRoot) { await teardown(relayRoot, [relay]); removeRoot(relayRoot); }
}

isolation.external_connections = [...external.values()];
isolation.sockets_seen = socketsSeen.size;
isolation.passed = isolation.performed ? isolation.samples > 0 && socketsSeen.size > 0 && !external.size : null;
const report = {
  environment,
  topology: 'loopback, embedded nostr relay, no STUN/TURN',
  options: { trials: TRIALS, messages: MESSAGES, timeout: TIMEOUT },
  metrics: summarize(samples),
  messages: messageSummary(messages),
  isolation,
  external_connections: isolation.external_connections,
  failures,
  fatal: fatal?.message ?? null,
  not_executed: [...NOT_EXECUTED, ...(fatal ? ['trials after a fatal error'] : [])],
  samples, message_samples: messages, trials,
};
console.log(formatMarkdown(report));
if (fatal) console.log(`\nFATAL: ${fatal.message}`);
if (opt.json) {
  mkdirSync(path.dirname(path.resolve(opt.json)), { recursive: true });
  writeFileSync(opt.json, JSON.stringify(report, null, 2) + '\n');
  log(`JSON report: ${path.resolve(opt.json)}`);
}
const leftover = [...ownedPids()].filter(alive);
if (leftover.length) log(`WARNING: owned processes still running: ${leftover.join(', ')}`);
process.exit(fatal || failures.length || isolation.passed === false || leftover.length ? 1 : 0);
