// Shared by test-relay-recovery.mjs and test-tunnel-reconnect.mjs: isolated daemons
// on this machine whose only signaling relay is the embedded Nostr relay of another one.
import { spawn, execFile } from 'node:child_process';
import { mkdirSync, writeFileSync, readFileSync, openSync, closeSync } from 'node:fs';
import { createServer, connect } from 'node:net';
import { networkInterfaces } from 'node:os';
import { randomBytes } from 'node:crypto';
import { promisify } from 'node:util';
import path from 'node:path';
import { parseSs, externalOf } from './connect-eval-report.mjs';

const run = promisify(execFile);
export const sleep = ms => new Promise(r => setTimeout(r, ms));
const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !k.startsWith('MISTL')));
export const secs = (from, to = Date.now()) => Math.round((to - from) / 100) / 10;

export async function until(probe, deadline, every = 200) {
  while (Date.now() < deadline) {
    try { const v = await probe(); if (v) return v; } catch { /* retried until the deadline */ }
    await sleep(every);
  }
  return null;
}
export async function need(what, probe, ms = 60000) {
  let last = '';
  const v = await until(async () => { try { return await probe(); } catch (e) { last = `: ${e.cause?.message ?? e.message}`; throw e; } }, Date.now() + ms);
  if (!v) throw new Error(`timed out: ${what}${last.replace(/\s+/g, " ").slice(-200)}`);
  return v;
}
// Below the range Linux gives outgoing connections, which could otherwise take
// the port of a daemon while it restarts.
const used = new Set();
export async function freePort() {
  for (;;) {
    const port = 20000 + Math.floor(Math.random() * 12000);
    if (used.has(port)) continue;
    used.add(port);
    const s = createServer();
    const free = await new Promise(ok => s.once('error', () => ok(false)).listen(port, '127.0.0.1', () => ok(true)));
    if (free) { await new Promise(r => s.close(r)); return port; }
  }
}
export const tcpOpen = port => new Promise(ok => {
  const s = connect(port, '127.0.0.1', () => { s.destroy(); ok(true); });
  s.once('error', () => ok(false));
});
/** One TCP round trip through a forward. */
export const echo = port => new Promise(ok => {
  const text = randomBytes(8).toString('hex');
  let got = '';
  const s = connect(port, '127.0.0.1', () => s.write(text));
  const done = v => { clearTimeout(timer); s.destroy(); ok(v); };
  const timer = setTimeout(() => done(false), 3000);
  s.on('data', d => { got += d; if (got === text) done(true); });
  s.once('error', () => done(false)).once('close', () => done(false));
});

/** `options`: `env` for the daemon, `network` (lines of `[network]`, instead of the relay's address),
 * `nostr: false` for a daemon with neither the relay nor a tunnel. */
export class Node {
  constructor(bin, root, name, relayPort, tunnelRoom, chatRoom, options = {}) {
    Object.assign(this, { bin, root, name, relayPort, tunnelRoom, chatRoom, options });
  }
  async prepare() {
    const relay = this.options.nostr ?? !this.tunnelRoom;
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
${this.options.network ?? `signaling_relays = ["ws://127.0.0.1:${this.relayPort}"]
ice_servers = []`}
[nostr]
enabled = ${relay}
listen = "${relay ? `127.0.0.1:${this.relayPort}` : await p()}"
rooms = []
signaling_bridge = false
upstreams = []
bridge_relays = []
${!this.tunnelRoom ? '' : `[tunnel]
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
  async cli(...args) { return this.exec(45000, args); }
  async exec(timeout, args) {
    const { stdout } = await run(this.bin, this.args(...args), { env: { ...env, HOME: this.root }, timeout });
    return stdout;
  }
  async json(...args) { return JSON.parse(await this.cli(...args)); }
  async start(ready = true) {
    const log = openSync(path.join(this.root, `${this.name}.log`), 'a');
    this.child = spawn(this.bin, this.args('daemon', 'run'), { env: { ...env, HOME: this.root, ...this.options.env }, stdio: ['ignore', log, log] });
    closeSync(log);
    this.exited = new Promise(r => this.child.once('exit', r));
    if (ready) await this.login();
  }
  async login() {
    await need(`${this.name} dashboard`, async () => {
      // Short: until the daemon has noted its port, the CLI may ask the port of the one
      // before, which a daemon of another trial can have by now and which never answers.
      const s = JSON.parse(await this.exec(5000, ['daemon', 'status']));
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
export const stated = (shown, joined) => {
  const states = [shown['tunnel status'].join_state, ...shown['chat rooms'].map(r => r.join_state), ...shown['topology.status'].join_states];
  const { rooms } = shown['status --brief'];
  return states.every(s => joined ? s === 'joined' : s === 'waiting' || s === 'connecting') && rooms?.total > 0 && rooms.joined === (joined ? rooms.total : 0);
};

const hostAddresses = new Set(Object.values(networkInterfaces()).flat().map(a => a.address.toLowerCase().replace(/%.*$/, '')));
/** Established or connecting sockets of `nodes` whose peer is not an address of this machine. */
export async function outside(nodes, seen) {
  const { stdout } = await run('ss', ['-tunapH'], { maxBuffer: 32 << 20 });
  const pids = new Set(nodes.map(n => n.child?.pid).filter(Boolean));
  for (const s of externalOf(parseSs(stdout, pids), hostAddresses)) seen.add(`${s.proto} ${s.peer}`);
}

export async function linked(x, y) {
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
export async function recovery(a, b, port, zero, limit) {
  const deadline = zero + limit;
  const at = async probe => await until(probe, deadline) ? secs(zero) : null;
  const [linked_s, tunnel_s, dm_ab_s, dm_ba_s] = await Promise.all([
    at(() => linked(a, b)), at(() => echo(port)),
    delivered(a, b, deadline).then(v => v ? secs(zero) : null), delivered(b, a, deadline).then(v => v ? secs(zero) : null)]);
  return { linked_s, tunnel_s, dm_ab_s, dm_ba_s };
}
export const worked = r => Object.values(r).every(v => v !== null);
