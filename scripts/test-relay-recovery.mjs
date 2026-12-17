// Do two isolated daemons that started without their only signaling relay work
// once it appears? Loopback signaling only: the relay is the embedded Nostr relay
// of a third daemon on 127.0.0.1; no STUN/TURN, no public relays, no updates.
// Procedure and results: docs/relay-recovery-2026-12-17.ja.md. Usage:
//   node scripts/test-relay-recovery.mjs [--bin PATH] [--cases normal,late:3,restart:20]
//     [--trials N] [--wait SECS] [--jobs N] [--label TEXT] [--json FILE]
//     [--playwright MODULE_DIR --shots DIR]
// Seconds count from the moment the relay accepts TCP (`normal`: from daemon start).
//   normal      the relay first, then both nodes
//   late:S      both nodes start S seconds before the relay
//   restart:S   linked, then the relay is down for S seconds and "b" restarts meanwhile
//   switch:S    like late, but both switch the tunnel to another room before the relay
// Where possible the tunnel forward is set up while the relay is absent. A trial passes
// when TCP through it and a DM each way work, and when every status output tells a
// room that is not joined (`join_state`, see `stated`) from one that is. A trial that does not recover in
// --wait seconds restarts both daemons, to see whether that helps.
// Exit status is nonzero when a trial fails or a TCP connection leaves this host.
import { spawn, execFile } from 'node:child_process';
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, rmSync, openSync, closeSync } from 'node:fs';
import { createServer, connect } from 'node:net';
import { networkInterfaces, tmpdir } from 'node:os';
import { randomBytes } from 'node:crypto';
import { createRequire } from 'node:module';
import { promisify, parseArgs } from 'node:util';
import path from 'node:path';
import { parseSs, externalOf } from './connect-eval-report.mjs';

const { values: opt } = parseArgs({ options: {
  bin: { type: 'string', default: 'target/debug/mistl' }, cases: { type: 'string', default: 'normal,late:3,late:30,restart:20' },
  trials: { type: 'string', default: '2' }, wait: { type: 'string', default: '90' }, jobs: { type: 'string', default: '4' },
  label: { type: 'string', default: '' }, json: { type: 'string' },
  playwright: { type: 'string' }, shots: { type: 'string' },
} });
if (process.platform !== 'linux') throw new Error('needs Linux (ss, /proc)');
const bin = path.resolve(opt.bin), WAIT = Number(opt.wait) * 1000;
const run = promisify(execFile);
const sleep = ms => new Promise(r => setTimeout(r, ms));
const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !k.startsWith('MISTL')));
const secs = (from, to = Date.now()) => Math.round((to - from) / 100) / 10;

async function until(probe, deadline, every = 200) {
  while (Date.now() < deadline) {
    try { const v = await probe(); if (v) return v; } catch { /* retried until the deadline */ }
    await sleep(every);
  }
  return null;
}
async function need(what, probe, ms = 60000) {
  const v = await until(probe, Date.now() + ms);
  if (!v) throw new Error(`timed out: ${what}`);
  return v;
}
// Below the range Linux gives outgoing connections, which could otherwise take
// the port of a daemon while it restarts.
const used = new Set();
async function freePort() {
  for (;;) {
    const port = 20000 + Math.floor(Math.random() * 12000);
    if (used.has(port)) continue;
    used.add(port);
    const s = createServer();
    const free = await new Promise(ok => s.once('error', () => ok(false)).listen(port, '127.0.0.1', () => ok(true)));
    if (free) { await new Promise(r => s.close(r)); return port; }
  }
}
const tcpOpen = port => new Promise(ok => {
  const s = connect(port, '127.0.0.1', () => { s.destroy(); ok(true); });
  s.once('error', () => ok(false));
});
/** One TCP round trip through a forward. */
const echo = port => new Promise(ok => {
  const text = randomBytes(8).toString('hex');
  let got = '';
  const s = connect(port, '127.0.0.1', () => s.write(text));
  const done = v => { clearTimeout(timer); s.destroy(); ok(v); };
  const timer = setTimeout(() => done(false), 3000);
  s.on('data', d => { got += d; if (got === text) done(true); });
  s.once('error', () => done(false)).once('close', () => done(false));
});

class Node {
  constructor(root, name, relayPort, tunnelRoom, chatRoom) { Object.assign(this, { root, name, relayPort, tunnelRoom, chatRoom }); }
  async prepare() {
    const relay = !this.tunnelRoom;
    const p = async () => `127.0.0.1:${await freePort()}`;
    const toml = `[update]
auto_check = false
auto_apply = false
[ui]
listen = "${await p()}"
[ai]
api_listen = "${await p()}"
[web]
enabled = false
listen = "${await p()}"
[stream]
rtsp_url = "rtsp://${await p()}/stream"
[network]
signaling_relays = ["ws://127.0.0.1:${this.relayPort}"]
ice_servers = []
[nostr]
enabled = ${relay}
listen = "${relay ? `127.0.0.1:${this.relayPort}` : await p()}"
rooms = []
signaling_bridge = false
upstreams = []
bridge_relays = []
${relay ? '' : `[tunnel]
enabled = true
auto_accept = true
room_id = "${this.tunnelRoom}"
[chat_relay]
enabled = true
rooms = ["${this.chatRoom}"]
`}`;
    // The channel directory depends on how the binary was built.
    for (const channel of ['dev', 'beta', 'stable']) {
      const dir = path.join(this.root, channel, this.name);
      for (const d of ['config', 'data']) mkdirSync(path.join(dir, d), { recursive: true, mode: 0o700 });
      writeFileSync(path.join(dir, 'config/config.toml'), toml, { mode: 0o600 });
      writeFileSync(path.join(dir, 'data/network-state.json'), '{"schema":1,"enabled":true}\n');
      writeFileSync(path.join(dir, 'data/autostart-decided'), '');
    }
  }
  args(...rest) { return ['--state-dir', this.root, '--instance', this.name, '--no-tray', ...rest]; }
  async cli(...args) {
    const { stdout } = await run(bin, this.args(...args), { env: { ...env, HOME: this.root }, timeout: 45000 });
    return stdout;
  }
  async json(...args) { return JSON.parse(await this.cli(...args)); }
  async start(ready = true) {
    const log = openSync(path.join(this.root, `${this.name}.log`), 'a');
    this.child = spawn(bin, this.args('daemon', 'run'), { env: { ...env, HOME: this.root }, stdio: ['ignore', log, log] });
    closeSync(log);
    this.exited = new Promise(r => this.child.once('exit', r));
    if (ready) await this.login();
  }
  async login() {
    await need(`${this.name} dashboard`, async () => {
      const s = await this.json('daemon', 'status');
      if (s.pid !== this.child.pid) return false;
      const r = await fetch(s.dashboard, { redirect: 'manual', signal: AbortSignal.timeout(5000) });
      this.cookie = r.headers.get('set-cookie').split(';')[0];
      this.base = s.dashboard;
      this.identity = `${s.build.instance_id}/${s.build.build_id}`;
      return true;
    });
    this.did = (await this.call('key.did')).did;
  }
  async call(cmd, args = {}) {
    const r = await fetch(new URL('/api/call', this.base), {
      method: 'POST', signal: AbortSignal.timeout(10000),
      headers: { 'x-mistl-ui': '1', 'x-mistl-instance': this.identity, cookie: this.cookie, 'content-type': 'application/json' },
      body: JSON.stringify({ cmd, args }),
    });
    const body = await r.json();
    if (!body.ok) throw new Error(`${this.name} ${cmd}: ${body.error}`);
    return body.data;
  }
  async stop(signal = 'SIGTERM') {
    if (!this.child || this.child.exitCode !== null || this.child.signalCode !== null) return;
    this.child.kill(signal);
    const timer = setTimeout(() => this.child.kill('SIGKILL'), 20000);
    await this.exited;
    clearTimeout(timer);
  }
  /** Room events, when the build prints them as `@EV {"ms","event","room","data"}`. */
  events() {
    return readFileSync(path.join(this.root, `${this.name}.log`), 'utf8').split('\n')
      .filter(l => l.includes('@EV ')).map(l => JSON.parse(l.slice(l.indexOf('@EV ') + 4)));
  }
  /** What the CLI and the dashboard's data say, reduced to what can differ. */
  async shown() {
    const [tunnel, chat, brief, topology] = await Promise.all([
      this.json('tunnel', 'status'), this.json('chat', 'rooms'), this.json('status', '--brief'), this.call('topology.status')]);
    return {
      'tunnel status': { running: tunnel.running, join_state: tunnel.join_state, peers: tunnel.peers.length },
      'chat rooms': chat.rooms.map(r => ({ joined: r.joined, join_state: r.join_state, join_error: r.join_error })),
      'status --brief': { network: brief.daemon.network, rooms: brief.daemon.rooms },
      'topology.status': { rooms: topology.room_peers.length, join_states: topology.room_peers.map(r => r.join_state),
        connected: topology.room_peers.map(r => r.peers.filter(p => p.state.toLowerCase() === 'connected').length) },
    };
  }
}

/** Whether every output says that all rooms are joined (`true`) or that none is (`false`). */
const stated = (shown, joined) => {
  const states = [shown['tunnel status'].join_state, ...shown['chat rooms'].map(r => r.join_state), ...shown['topology.status'].join_states];
  const { rooms } = shown['status --brief'];
  return states.every(s => joined ? s === 'joined' : s === 'waiting' || s === 'connecting') && rooms?.total > 0 && rooms.joined === (joined ? rooms.total : 0);
};

const hostAddresses = new Set(Object.values(networkInterfaces()).flat().map(a => a.address.toLowerCase().replace(/%.*$/, '')));
/** Established or connecting sockets of `nodes` whose peer is not an address of this machine. */
async function outside(nodes, seen) {
  const { stdout } = await run('ss', ['-tunapH'], { maxBuffer: 32 << 20 });
  const pids = new Set(nodes.map(n => n.child?.pid).filter(Boolean));
  for (const s of externalOf(parseSs(stdout, pids), hostAddresses)) seen.add(`${s.proto} ${s.peer}`);
}

async function linked(x, y) {
  const has = async (n, o) => (await n.call('topology.status')).room_peers
    .some(r => r.room === n.tunnelRoom && r.peers.some(p => p.did === o.did && p.state.toLowerCase() === 'connected'));
  return await has(x, y) && await has(y, x);
}

async function delivered(from, to, deadline) {
  return until(async () => {
    const text = randomBytes(6).toString('hex');
    const { id } = (await from.call('dm.send', { did: to.did, text })).message;
    return until(async () => (await to.call('dm.history', { did: from.did })).messages.some(m => m.text === text)
      && (await from.call('dm.history', { did: to.did })).messages.some(m => m.id === id && m.status === 'delivered'),
    Math.min(deadline, Date.now() + 5000), 100);
  }, deadline, 500);
}

/** Seconds from `zero` until each kind of traffic works; null if it never did. */
async function recovery(a, b, port, zero, limit) {
  const deadline = zero + limit;
  const at = async probe => await until(probe, deadline) ? secs(zero) : null;
  const [linked_s, tunnel_s, dm_ab_s, dm_ba_s] = await Promise.all([
    at(() => linked(a, b)), at(() => echo(port)),
    delivered(a, b, deadline).then(v => v ? secs(zero) : null), delivered(b, a, deadline).then(v => v ? secs(zero) : null)]);
  return { linked_s, tunnel_s, dm_ab_s, dm_ba_s };
}
const worked = r => Object.values(r).every(v => v !== null);

/** An open dashboard page of `node`: nothing is reloaded between two looks at it. */
async function dashboard(node, name) {
  const { chromium } = createRequire(import.meta.url)(path.resolve(opt.playwright));
  const browser = await chromium.launch();
  const page = await (await browser.newContext({ viewport: { width: 1200, height: 900 }, locale: 'ja-JP' })).newPage();
  await page.goto((await node.json('daemon', 'status')).dashboard);
  mkdirSync(opt.shots, { recursive: true });
  return {
    async look(phase) {
      const seen = {};
      // The graph is polled only while it is on screen; the chat panel shows its data.
      for (const [panel, selector, again = ''] of [['panel-chat-relay', '#panel-chat-relay'], ['panel-tunnel', '.tunnel-connect-card'], ['panel-overview', '#topology-svg'], ['panel-chat-relay', '#topo-strip-chat-relay', '-again']]) {
        await page.evaluate(p => { location.hash = p; }, panel);
        if (panel === 'panel-overview') await page.locator(selector).scrollIntoViewIfNeeded();
        await sleep(3500);
        seen[panel + again] = panel === 'panel-overview' ? await page.locator('#topology-svg').getAttribute('aria-label')
          : (await page.locator(selector).innerText()).replace(/\s+/g, ' ').slice(0, 260);
        await page.screenshot({ path: path.join(opt.shots, `${opt.label}-${name}-${phase}-${panel}${again}.png`) });
      }
      return seen;
    },
    close: () => browser.close(),
  };
}

async function trial(name, number) {
  const [kind, value] = name.split(':');
  const delay = Number(value || 0) * 1000;
  const root = mkdtempSync(path.join(tmpdir(), 'mistl-relay-recovery-'));
  const [relayPort, forwardPort] = [await freePort(), await freePort()];
  const rooms = ['t', 'c', 'n'].map(p => `${p}-${randomBytes(6).toString('hex')}`);
  const relay = new Node(root, 'relay', relayPort);
  const a = new Node(root, 'a', relayPort, rooms[0], rooms[1]), b = new Node(root, 'b', relayPort, rooms[0], rooms[1]);
  const nodes = [a, b, relay], external = new Set(), row = { build: opt.label, case: name, trial: number };
  const service = createServer(s => { s.on('error', () => {}); s.pipe(s); });
  const target = await freePort();
  await new Promise(r => service.listen(target, '127.0.0.1', r));
  let sampling = true, page;
  const sampler = (async () => { while (sampling) { await outside(nodes, external).catch(() => {}); await sleep(1000); } })();
  const relayUp = async () => {
    const ready = relay.start(false);
    await need('the relay port', () => tcpOpen(relayPort), 30000);
    await ready;
    return Date.now();
  };
  const forward = async () => {
    await a.cli('tunnel', 'serve', String(target));
    await b.cli('tunnel', 'connect', b.tunnelRoom, `${forwardPort}:${target}`);
  };
  try {
    for (const n of nodes) await n.prepare();
    let began = Date.now(), zero;
    if (kind === 'normal' || kind === 'restart') {
      await relayUp();
      zero = began = Date.now();
      await Promise.all([a.start(), b.start()]);
      await forward();
    }
    if (kind === 'restart') {
      if (!worked(await recovery(a, b, forwardPort, zero, WAIT))) throw new Error('no link before the outage');
      await relay.stop();
      began = Date.now();
      await b.stop();
      await b.start();
    }
    if (kind === 'late' || kind === 'switch') {
      await Promise.all([a.start(), b.start()]);
      if (kind === 'switch') {
        await sleep(Math.max(0, delay / 2 - (Date.now() - began)));
        for (const n of [a, b]) { await n.cli('tunnel', 'room', rooms[2]); n.tunnelRoom = rooms[2]; }
      }
      await forward();
    }
    if (kind !== 'normal') {
      if (opt.playwright && number === 0) { page = await dashboard(b, name.replace(':', '')); row.page_before = await page.look('before'); }
      await sleep(Math.max(0, delay - (Date.now() - began) - 2000));
      row.shown_before = await b.shown();
      await sleep(Math.max(0, delay - (Date.now() - began)));
      row.relay_absent_s = secs(began);
      zero = await relayUp();
    }
    row.recovery = await recovery(a, b, forwardPort, zero, WAIT);
    // Rooms retry on their own schedules, so the last one may join later. Looked at
    // only once the traffic checks are over, so the time is an upper bound.
    const look = async key => stated(row[key] = await b.shown(), true);
    const all = await look('shown_after') || await until(() => look('shown_after'), zero + WAIT, 500);
    row.all_joined_shown_s = all ? secs(zero) : null;
    row.stated = all === true && (!row.shown_before || stated(row.shown_before, false));
    row.ok = worked(row.recovery) && row.stated;
    if (page) row.page_after = await page.look('after');
    const codes = { 9: 'ALL_CONNECTIONS_LOST', 10: 'ROOM_JOINED', 11: 'ROOM_JOIN_FAILED', 12: 'ROOM_LEFT' };
    row.events = Object.fromEntries([a, b].map(n => [n.name, n.events().map(e =>
      ({ s: secs(zero, e.ms), event: codes[e.event], room: ['tunnel', 'chat', 'tunnel2'][rooms.indexOf(e.room)] ?? 'other', ...(e.data ? { data: e.data.slice(0, 120) } : {}) }))]));
    if (!row.ok) {
      row.stuck = await Promise.all([a, b].map(n => n.json('tunnel', 'status')));
      await Promise.all([a.stop(), b.stop()]);
      const again = Date.now();
      await Promise.all([a.start(), b.start()]);
      row.after_daemon_restart = await recovery(a, b, forwardPort, again, 60000);
      await until(async () => stated(row.shown_after_restart = await b.shown(), true), Date.now() + 10000, 500);
    }
  } catch (e) {
    row.ok = false;
    row.error = String(e.stderr || e.message).replace(/token=[^\s&"]+/g, 'token=***').slice(0, 400);
  } finally {
    sampling = false;
    await sampler;
    await page?.close();
    await Promise.all(nodes.map(n => n.stop()));
    service.close();
    rmSync(root, { recursive: true, force: true });
  }
  row.external = [...external];
  return row;
}

const queue = opt.cases.split(',').flatMap(c => Array.from({ length: Number(opt.trials) }, (_, i) => [c, i]));
const rows = [];
await Promise.all(Array.from({ length: Number(opt.jobs) }, async () => {
  for (let next; (next = queue.shift());) {
    const row = await trial(...next);
    rows.push(row);
    console.error(`${row.build} ${row.case} #${row.trial} ${row.ok ? 'ok' : 'FAIL'} stated=${row.stated} ${JSON.stringify(row.recovery ?? row.error)}`);
  }
}));
rows.sort((x, y) => x.case.localeCompare(y.case) || x.trial - y.trial);
if (opt.json) writeFileSync(opt.json, rows.map(r => JSON.stringify(r) + '\n').join(''));
else console.log(JSON.stringify(rows, null, 2));
process.exitCode = rows.every(r => r.ok && !r.external.length) ? 0 : 1;
