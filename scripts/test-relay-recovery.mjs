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
import { mkdtempSync, mkdirSync, writeFileSync, rmSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { randomBytes } from 'node:crypto';
import { createRequire } from 'node:module';
import { parseArgs } from 'node:util';
import path from 'node:path';
import { Node, echo, freePort, need, outside, recovery, secs, sleep, stated, tcpOpen, until, worked } from './relay-lab.mjs';

const { values: opt } = parseArgs({ options: {
  bin: { type: 'string', default: 'target/debug/mistl' }, cases: { type: 'string', default: 'normal,late:3,late:30,restart:20' },
  trials: { type: 'string', default: '2' }, wait: { type: 'string', default: '90' }, jobs: { type: 'string', default: '4' },
  label: { type: 'string', default: '' }, json: { type: 'string' },
  playwright: { type: 'string' }, shots: { type: 'string' },
} });
if (process.platform !== 'linux') throw new Error('needs Linux (ss, /proc)');
const bin = path.resolve(opt.bin), WAIT = Number(opt.wait) * 1000;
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
  const relay = new Node(bin, root, 'relay', relayPort);
  const a = new Node(bin, root, 'a', relayPort, rooms[0], rooms[1]), b = new Node(bin, root, 'b', relayPort, rooms[0], rooms[1]);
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
