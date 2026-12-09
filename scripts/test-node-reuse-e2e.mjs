// Live two-daemon check that a restarted node is reachable again under the
// same node ID. mistl derives its mistlib node ID from its identity, so a
// restart rejoins with the ID the peer still holds (possibly stale) state for.
// Restarts "two" gracefully (`daemon stop`), abruptly (SIGKILL, no leave), and
// via `network off` -> `network on`; after each, DMs must flow both ways.
// Prints how long it took until a DM got through in each direction.
// Needs the public signaling relays (Nostr). Isolated state, no autostart or
// install changes. Usage:
//   node scripts/test-node-reuse-e2e.mjs [path-to-mistl-binary]
// REUSE_LOG=<dir> writes the daemons' output there and keeps their state
// directory (each instance's data/daemon.log) for inspection.
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { mkdtempSync, existsSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { randomBytes } from 'node:crypto';
import path from 'node:path';

const bin = path.resolve(process.argv[2] || `target/debug/mistl${process.platform === 'win32' ? '.exe' : ''}`);
const root = mkdtempSync(path.join(tmpdir(), 'mistl-reuse-e2e-'));
const common = instance => ['--state-dir', root, '--instance', instance, '--no-tray'];
const sleep = ms => new Promise(r => setTimeout(r, ms));
const t0 = Date.now();
const log = msg => console.log(`[${((Date.now() - t0) / 1000).toFixed(1)}s] ${msg}`);
// Generous on purpose: a stuck stale session would exceed it, a working
// reconnect normally takes seconds.
const RECONNECT_MS = 90000;

const cli = (instance, args, timeout = 15000) => {
  const r = spawnSync(bin, [...common(instance), ...args], { encoding: 'utf8', windowsHide: true, timeout });
  if (r.status !== 0) throw new Error((r.stderr || String(r.error)).replace(/token=[^\s&"]+/g, 'token=***'));
  return JSON.parse(r.stdout);
};
async function waitFor(what, fn, ms, every = 500) {
  const deadline = Date.now() + ms;
  let last;
  while (Date.now() < deadline) {
    try { const v = await fn(); if (v) return v; } catch (e) { last = e; }
    await sleep(every);
  }
  throw new Error(`timed out waiting for ${what}${last ? `: ${last.message}` : ''}`);
}
import { openSync } from 'node:fs';
function start(instance) {
  const out = process.env.REUSE_LOG ? openSync(`${process.env.REUSE_LOG}/${instance}.log`, 'a') : 'ignore';
  const child = spawn(bin, [...common(instance), 'daemon', 'run'], { windowsHide: true, stdio: ['ignore', out, out] });
  child.unref();
}
const alive = pid => { try { process.kill(pid, 0); return true; } catch { return false; } };
async function stopped(pid) {
  for (let i = 0; i < 100; i++) { if (!alive(pid)) return; await sleep(100); }
  throw new Error(`owned process ${pid} did not exit`);
}

class Node {
  constructor(name) { this.name = name; }
  async refresh() {
    this.status = cli(this.name, ['daemon', 'status']);
    const login = await fetch(this.status.dashboard, { redirect: 'manual' });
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
    });
    const body = await r.json();
    if (!body.ok) throw new Error(`${this.name} ${cmd}: ${body.error}`);
    return body.data;
  }
}

const owned = new Set();
let failure = null;
try {
  log(`binary ${bin}`);
  start('one'); start('two');
  const one = new Node('one'), two = new Node('two');
  await waitFor('daemons up', async () => { await one.refresh(); await two.refresh(); return true; }, 20000, 300);
  owned.add(one.status.pid); owned.add(two.status.pid);
  for (const n of [one, two]) {
    const before = n.status.pid;
    assert.ok(['on', 'restarting'].includes(cli(n.name, ['network', 'on'], 70000).state));
    await waitFor(`${n.name} network on`, async () => {
      const s = cli(n.name, ['daemon', 'status']);
      return s.pid !== before && s.network.state === 'on';
    }, 30000, 300);
    await n.refresh(); owned.add(n.status.pid);
  }
  const oneDid = (await one.call('key.did')).did, twoDid = (await two.call('key.did')).did;

  // The tunnel room is persisted ([tunnel] enabled + room_id), so a restarted
  // daemon rejoins it by itself; nothing is re-run on "two" after a restart.
  const room = 'reuse' + randomBytes(5).toString('hex');
  for (const n of [one, two]) {
    await n.call('tunnel.room.set', { room });
    assert.equal((await n.call('tunnel.start')).room, room);
  }
  const hist = async (n, did) => (await n.call('dm.history', { did })).messages;
  // DMs are sent once (no retry): one sent into a stale session is lost.
  // Resend until one is delivered and report how long recovery took.
  const deliver = async (from, to, toDid, fromDid, label) => {
    const t = Date.now();
    for (let attempt = 1; Date.now() - t < RECONNECT_MS; attempt++) {
      const text = `${label} ${from.name}->${to.name} #${attempt} ${randomBytes(3).toString('hex')}`;
      let sent;
      try { sent = (await from.call('dm.send', { did: toDid, text })).message; } catch { await sleep(1000); continue; }
      try {
        await waitFor(`${label}: ${to.name} receives`, async () => (await hist(to, fromDid)).some(m => m.text === text), 5000);
        await waitFor(`${label}: delivered`, async () =>
          (await hist(from, toDid)).some(m => m.id === sent.id && m.status === 'delivered'), 5000);
        return { secs: (Date.now() - t) / 1000, attempt };
      } catch { /* lost or still reconnecting: try again */ }
    }
    throw new Error(`${label}: no DM ${from.name}->${to.name} delivered within ${RECONNECT_MS / 1000}s`);
  };
  const exchange = async label => {
    const a = await deliver(one, two, twoDid, oneDid, label);
    const b = await deliver(two, one, oneDid, twoDid, label);
    return `one->two ${a.secs.toFixed(1)}s (attempt ${a.attempt}), two->one ${b.secs.toFixed(1)}s (attempt ${b.attempt})`;
  };
  const online = (n, did) => async () => {
    const p = (await n.call('peers.ls')).peers.find(x => x.did === did);
    return p && p.online && p.rooms.includes(room);
  };
  await waitFor('peers online', async () => (await online(one, twoDid)()) && (await online(two, oneDid)()), 120000, 1000);
  log(`baseline: ${await exchange('baseline')}`);

  // Restart "two" under the same identity and confirm it is the same node.
  const restartTwo = async (label, stop) => {
    const before = two.status.pid;
    await stop(before);
    await stopped(before);
    const tDown = Date.now();
    start('two');
    await waitFor('two back up', async () => { await two.refresh(); return two.status.pid !== before; }, 30000, 300);
    owned.add(two.status.pid);
    await waitFor('two network on', async () => cli('two', ['daemon', 'status']).network.state === 'on', 30000, 300);
    assert.equal((await two.call('key.did')).did, twoDid, 'identity (and node ID) is reused');
    const result = await exchange(label);
    log(`${label} PASS: ${result} (old process exited ${((Date.now() - tDown) / 1000).toFixed(1)}s ago)`);
  };
  await restartTwo('graceful restart', async () => { cli('two', ['daemon', 'stop']); });
  await restartTwo('abrupt restart (SIGKILL)', async pid => { process.kill(pid, 'SIGKILL'); });

  // network off -> on relaunches the daemon in place twice.
  {
    const before = two.status.pid;
    cli('two', ['network', 'off']);
    await waitFor('two off', async () => { const s = cli('two', ['daemon', 'status']); return s.pid !== before && s.network.state === 'off'; }, 30000, 300);
    const off = cli('two', ['daemon', 'status']).pid; owned.add(off);
    assert.ok(['on', 'restarting'].includes(cli('two', ['network', 'on'], 70000).state));
    await waitFor('two on', async () => { const s = cli('two', ['daemon', 'status']); return s.pid !== off && s.network.state === 'on'; }, 30000, 300);
    await two.refresh(); owned.add(two.status.pid);
    log(`network off/on PASS: ${await exchange('network off/on')}`);
  }
  log('ALL PASS');
} catch (e) {
  failure = e;
  if (process.env.REUSE_LOG) {
    for (const [n, other] of [['one', 'two'], ['two', 'one']]) {
      try {
        const node = new Node(n); await node.refresh();
        console.error(n, 'peers', JSON.stringify((await node.call('peers.ls')).peers));
        console.error(n, 'tunnel', JSON.stringify(await node.call('tunnel.status')).slice(0, 600));
      } catch (x) { console.error(n, 'dump failed', x.message); }
    }
  }
  console.error(`FAIL: ${e.stack || e}`);
} finally {
  for (const name of ['one', 'two']) { try { cli(name, ['daemon', 'stop']); } catch {} }
  await sleep(800);
  for (const pid of owned) { try { await stopped(pid); } catch { /* never kill unrelated processes by name */ } }
  if (process.env.REUSE_LOG) console.error(`kept state (daemon.log per instance) in ${root}`);
  else if (path.dirname(root) === path.resolve(tmpdir()) && path.basename(root).startsWith('mistl-reuse-e2e-') && existsSync(root)) {
    try { rmSync(root, { recursive: true, force: true }); } catch {}
  }
  process.exit(failure ? 1 : 0);
}
