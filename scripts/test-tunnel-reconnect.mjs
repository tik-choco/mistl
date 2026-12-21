// Does a tunnel between two isolated daemons come back by itself after a late relay,
// a late peer, an outage or a suspended machine? Nothing leaves this machine: the
// relay is the embedded Nostr relay of a third daemon, and link-shim.c refuses every
// other address. By default the daemons run mistl's default configuration and get the
// relay from a local stand-in for the published relay list, so releases that cannot
// name a relay work too. Linux with cc and openssl. Procedure and results:
// docs/tunnel-reconnect-2026-12-18.ja.md. Usage:
//   node scripts/test-tunnel-reconnect.mjs [--bin [LABEL=]PATH]... [--cases LIST]
//     [--trials N] [--wait SECS] [--jobs N] [--json FILE] [--keep DIR: copy the logs]
//     [--direct: name the relay in [network] signaling_relays instead]
//     [--third: one more node stays in both rooms with "a" all the time]
// PATH,PATH runs different builds as "a" (which serves) and "b" (which connects).
// Every trial first links both nodes and sets up a forward (`first`), then:
//   first          nothing more
//   relay:S        both start S seconds before the relay
//   offline:S      both start S seconds before they get a network (no DNS, no route)
//   offline1:S     the same for "b" only
//   peer:S         "a" starts S seconds before "b"
//   relay-restart:S  the relay is down for S seconds under a working link
//   cut:S          the link of "b" is cut for S seconds. From 15 s on, TCP connections
//                  opened before stay dead without a word, as behind a NAT
//   udp:S          datagrams of "b" are lost for S seconds; its relay connection stays up,
//                  as in a short Wi-Fi drop that TCP rides out
//   sleep:S        "b" is suspended for S seconds, its monotonic clock standing still
//   kill:S         "b" is killed and started again S seconds later
// Seconds count from the moment the cause is gone. A trial passes when TCP through the
// tunnel and a DM each way work within --wait seconds, and each node sees the other in
// both rooms (`tunnel_room_s`, `chat_room_s`). Otherwise the tunnel of "b" and then
// of "a" is restarted (`tunnel stop`, `tunnel start`), and if that is not enough both
// daemons, to see what each helps. `timeline` is what `tunnel status` said and
// whether the tunnel carried traffic, once a second, changes only.
import { execFileSync } from 'node:child_process';
import { copyFileSync, mkdirSync, mkdtempSync, openSync, readFileSync, rmSync, writeFileSync, writeSync } from 'node:fs';
import { connect, createServer } from 'node:net';
import { networkInterfaces, tmpdir } from 'node:os';
import { randomBytes } from 'node:crypto';
import { createServer as createTls } from 'node:tls';
import { parseArgs } from 'node:util';
import { fileURLToPath } from 'node:url';
import path from 'node:path';
import { Node, echo, freePort, need, outside, recovery, secs, sleep, tcpOpen, until, worked } from './relay-lab.mjs';

const { values: opt } = parseArgs({ options: {
  bin: { type: 'string', multiple: true, default: ['target/debug/mistl'] },
  cases: { type: 'string', default: 'first,relay:20,offline:20,peer:30,relay-restart:20,cut:10,cut:60,sleep:60,kill:5' },
  trials: { type: 'string', default: '2' }, wait: { type: 'string', default: '120' }, jobs: { type: 'string', default: '4' },
  json: { type: 'string' }, keep: { type: 'string' }, direct: { type: 'boolean' }, third: { type: 'boolean' },
} });
if (process.platform !== 'linux') throw new Error('needs Linux (ss, LD_PRELOAD)');
const WAN = '127.0.0.77', WAIT = Number(opt.wait) * 1000;
const builds = opt.bin.map(b => {
  const [, label = '', paths] = b.match(/^(?:([^=/]*)=)?(.*)$/);
  const bins = paths.split(',').map(p => path.resolve(p));
  return { label, bins: [bins[0], bins[1] ?? bins[0]] };
});
// The host that daemons ask for relays by default, as mistlib defines it.
const here = path.dirname(fileURLToPath(import.meta.url));
const signaling = readFileSync(path.join(here, '../.mistlib-src/mistlib-core/src/config/signaling.rs'), 'utf8');
const listHost = new URL(signaling.match(/DEFAULT_NOSTR_RELAY_LIST_URL: &str = "([^"]+)"/)[1]).hostname;
const lab = mkdtempSync(path.join(tmpdir(), 'mistl-reconnect-lab-'));
const shim = path.join(lab, 'link-shim.so');
execFileSync('cc', ['-shared', '-fPIC', '-O2', '-o', shim, path.join(here, 'link-shim.c'), '-ldl']);
execFileSync('openssl', ['req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1', '-nodes', '-days', '2',
  '-subj', `/CN=${listHost}`, '-addext', `subjectAltName=DNS:${listHost}`,
  '-keyout', path.join(lab, 'key.pem'), '-out', path.join(lab, 'cert.pem')], { stdio: 'ignore' });
const tls = { key: readFileSync(path.join(lab, 'key.pem')), cert: readFileSync(path.join(lab, 'cert.pem')) };
const own = Object.values(networkInterfaces()).flat().map(a => a.address);
const listen = (server, port) => new Promise((ok, no) => server.once('error', no).listen(port, WAN, ok));

/** The only way from one node to the relay and the relay list, and its state. */
class Link {
  static async open(root, name, relayPort) {
    const link = new Link();
    Object.assign(link, { relayPort, port: await freePort(), listPort: await freePort(), pairs: new Set(), held: false, slept: 0n });
    const file = path.join(root, `${name}.link`);
    writeFileSync(file, Buffer.alloc(16));
    link.fd = openSync(file, 'r+');
    link.relay = createServer({ allowHalfOpen: true }, s => link.accept(s));
    link.list = createTls(tls, s => {
      s.on('error', () => {});
      s.once('data', () => {
        const body = JSON.stringify([link.url]);
        if (!link.held) s.end(`HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: ${body.length}\r\nConnection: close\r\n\r\n${body}`);
      });
    });
    link.list.on('tlsClientError', () => {});
    await listen(link.relay, link.port);
    await listen(link.list, link.listPort);
    link.env = { LD_PRELOAD: shim, LINK_STATE: file, LINK_LIST_HOST: listHost, LINK_LIST_PORT: String(link.listPort), LINK_ALLOW: `,${own.join(',')},`, SSL_CERT_FILE: path.join(lab, 'cert.pem') };
    return link;
  }
  get url() { return `ws://relay.test:${this.port}`; }
  accept(client) {
    const pair = { client };
    this.pairs.add(pair);
    client.on('error', () => {}).once('close', () => { pair.relay?.destroy(); this.pairs.delete(pair); });
    if (this.held) client.pause(); else this.forward(pair);
  }
  forward(pair) {
    const relay = pair.relay = connect(this.relayPort, '127.0.0.1');
    relay.on('error', () => pair.client.resetAndDestroy()).once('close', () => { if (!pair.dead) pair.client.destroy(); });
    pair.client.pipe(relay);
    relay.pipe(pair.client);
  }
  set(link, sleptMs = 0) {
    this.slept += BigInt(Math.floor(sleptMs * 1e6));
    const state = Buffer.alloc(16);
    state.writeBigInt64LE(BigInt(link));
    state.writeBigInt64LE(this.slept, 8);
    writeSync(this.fd, state, 0, 16, 0);
  }
  /** Packets vanish, connections stay open. */
  hold(link) {
    this.held = true;
    this.set(link);
    for (const p of this.pairs) { p.client.unpipe(); p.client.pause(); p.relay?.unpipe(); p.relay?.pause(); }
  }
  /** `forgotten`: connections from before stay silent for good, and the relay has dropped them. */
  release(forgotten, sleptMs = 0) {
    this.held = false;
    this.set(0, sleptMs);
    for (const p of this.pairs) {
      if (forgotten) { p.dead = true; p.relay?.destroy(); } else if (p.relay) { p.client.pipe(p.relay); p.relay.pipe(p.client); } else this.forward(p);
    }
  }
  close() {
    for (const p of this.pairs) { p.client.destroy(); p.relay?.destroy(); }
    this.relay.close();
    this.list.close();
  }
}

/** What both nodes say about the tunnel and whether it carries traffic, changes only. */
function watch(nodes, port, began) {
  const timeline = [];
  let on = true, last;
  const done = (async () => {
    while (on) {
      const say = async n => {
        if (n.asleep) return 'asleep';
        const s = await n.call('tunnel.status').catch(() => null);
        return s ? `${s.running ? 'running' : 'stopped'} ${s.join_state ?? '-'} ${s.peers.length}` : 'no answer';
      };
      const [a, b, carries] = await Promise.all([...nodes.map(say), echo(port)]);
      const now = JSON.stringify([a, b, carries]);
      if (now !== last) timeline.push({ s: secs(began()), a, b, carries });
      last = now;
      await sleep(1000);
    }
  })();
  return { timeline, stop: () => { on = false; return done; } };
}

async function inRoom(x, y, room) {
  return (await x.call('topology.status')).room_peers
    .some(r => r.room === room && r.peers.some(p => p.did === y.did && p.state.toLowerCase() === 'connected'));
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
/** Seconds from `zero` until each works on its own; null if it did not within `limit`. A DM may take any shared room. */
async function features(a, b, port, zero, limit) {
  const deadline = zero + limit;
  const at = async probe => await until(probe, deadline) ? secs(zero) : null;
  const both = room => async () => await inRoom(a, b, a[room]) && await inRoom(b, a, b[room]);
  const [tunnel_room_s, chat_room_s, tunnel_s, dm_ab_s, dm_ba_s] = await Promise.all([
    at(both('tunnelRoom')), at(both('chatRoom')), at(() => echo(port)),
    delivered(a, b, deadline).then(v => v ? secs(zero) : null), delivered(b, a, deadline).then(v => v ? secs(zero) : null)]);
  return { tunnel_room_s, chat_room_s, tunnel_s, dm_ab_s, dm_ba_s };
}
/** `tunnel stop` and `tunnel start` on one node; the moment it starts again. */
async function tunnelRestart(n) {
  await n.cli('tunnel', 'stop');
  const at = Date.now();
  await n.cli('tunnel', 'start');
  return at;
}

async function trial({ label, bins }, name, number) {
  const [kind, value] = name.split(':');
  const S = Number(value || 0) * 1000;
  const root = mkdtempSync(path.join(tmpdir(), 'mistl-reconnect-'));
  const [relayPort, forwardPort, target] = [await freePort(), await freePort(), await freePort()];
  const rooms = ['t', 'c'].map(p => `${p}-${randomBytes(6).toString('hex')}`);
  const links = [await Link.open(root, 'a', relayPort), await Link.open(root, 'b', relayPort)];
  const [link] = links.slice(1);
  const relay = new Node(bins[0], root, 'relay', relayPort, undefined, undefined, { env: { LD_PRELOAD: shim, LINK_ALLOW: `,${own.join(',')},` } });
  const [a, b] = ['a', 'b'].map((n, i) => new Node(bins[i], root, n, relayPort, ...rooms, {
    env: { ...links[i].env, RUST_LOG: process.env.RUST_LOG ?? 'info,mistl::tunnel=debug,mistl::net=debug' },
    network: opt.direct ? `signaling_relays = ["${links[i].url}"]\nice_servers = []` : '' }));
  const third = opt.third && new Node(bins[0], root, 'third', relayPort, ...rooms, { env: links[0].env,
    network: opt.direct ? `signaling_relays = ["${links[0].url}"]\nice_servers = []` : '' });
  const nodes = [a, b, relay, ...third ? [third] : []], external = new Set(), row = { build: label, case: name, trial: number };
  const service = createServer(s => { s.on('error', () => {}); s.pipe(s); });
  await new Promise(r => service.listen(target, '127.0.0.1', r));
  let sampling = true, watching, zero;
  const sampler = (async () => { while (sampling) { await outside(nodes, external).catch(() => {}); await sleep(1000); } })();
  const relayUp = async () => { const r = relay.start(false); await need('the relay port', () => tcpOpen(relayPort), 30000); await r; };
  const both = f => Promise.all([a, b].map(f));
  const restart = async () => { await both(n => n.stop()); const at = Date.now(); await both(n => n.start()); return at; };
  try {
    for (const n of nodes) await n.prepare();
    await relayUp();
    await third?.start?.();
    let at = Date.now();
    await both(n => n.start());
    await a.cli('tunnel', 'serve', String(target));
    await b.cli('tunnel', 'connect', b.tunnelRoom, `${forwardPort}:${target}`);
    row.first = await recovery(a, b, forwardPort, at, 45000);
    for (row.first_restarts = 0; !worked(row.first_restarts ? row.relinked : row.first); row.first_restarts++) {
      if (row.first_restarts === 3) throw new Error('no link before the case');
      at = await restart();
      row.relinked = await recovery(a, b, forwardPort, at, 30000);
    }
    if (kind === 'first') { row.ok = worked(row.first); return row; }

    // The cause, for S seconds. `zero` is the moment it is gone.
    const starts = ['relay', 'offline', 'offline1', 'peer'].includes(kind);
    if (starts) await both(n => n.stop());
    else if (kind !== 'kill') await sleep(3000);
    const began = Date.now();
    const rest = async () => { await sleep(Math.max(0, S - (Date.now() - began))); zero = Date.now(); };
    if (!starts) watching = watch([a, b], forwardPort, () => zero ?? Date.now());
    if (kind === 'relay') {
      await relay.stop();
      await both(n => n.start());
      watching = watch([a, b], forwardPort, () => zero ?? Date.now());
      await rest();
      await relayUp();
      zero = Date.now();
    } else if (kind === 'offline' || kind === 'offline1') {
      const down = kind === 'offline' ? links : [link];
      for (const l of down) l.hold(2);
      await both(n => n.start());
      watching = watch([a, b], forwardPort, () => zero ?? Date.now());
      await rest();
      for (const l of down) l.release(true);
    } else if (kind === 'peer') {
      await a.start();
      await rest();
      await b.start();
      watching = watch([a, b], forwardPort, () => zero);
    } else if (kind === 'relay-restart') {
      await relay.stop();
      await rest();
      await relayUp();
      zero = Date.now();
    } else if (kind === 'cut') {
      link.hold(1);
      await rest();
      link.release(S >= 15000);
    } else if (kind === 'udp') {
      link.set(1);
      await rest();
      link.set(0);
    } else if (kind === 'sleep') {
      b.asleep = true;
      link.hold(1);
      links[0].set(1); // nothing may wait in the sleeping node's sockets
      b.child.kill('SIGSTOP');
      await rest();
      links[0].set(0);
      link.release(S >= 15000, zero - began);
      b.child.kill('SIGCONT');
      b.asleep = false;
    } else if (kind === 'kill') {
      await b.stop('SIGKILL');
      await rest();
      await b.start();
    } else throw new Error(`unknown case ${name}`);
    row.recovery = await features(a, b, forwardPort, zero, WAIT);
    row.ok = worked(row.recovery);
    await watching.stop();
    row.timeline = watching.timeline;
    if (!row.ok) {
      row.stuck = await both(n => n.json('tunnel', 'status'));
      // The tunnel's own room only: what the other rooms do then tells whether they come back.
      row.after_tunnel_restart_b = await features(a, b, forwardPort, await tunnelRestart(b), 60000);
      if (!worked(row.after_tunnel_restart_b)) row.after_tunnel_restart_a = await features(a, b, forwardPort, await tunnelRestart(a), 60000);
      if (!worked(row.after_tunnel_restart_a ?? row.after_tunnel_restart_b)) row.after_daemon_restart = await features(a, b, forwardPort, await restart(), 60000);
    }
  } catch (e) {
    row.ok = false;
    row.error = String(e.stderr || e.message).replace(/token=[^\s&"]+/g, 'token=***').slice(0, 400);
  } finally {
    sampling = false;
    await sampler;
    await watching?.stop();
    if (b.asleep) b.child.kill('SIGCONT');
    await Promise.all(nodes.map(n => n.stop()));
    if (opt.keep) {
      mkdirSync(opt.keep, { recursive: true });
      for (const n of ['a', 'b', 'relay']) try { copyFileSync(path.join(root, `${n}.log`), path.join(opt.keep, `${[label, name.replace(':', ''), number, row.ok ? 'ok' : 'fail', n].join('-')}.log`)); } catch { /* not started */ }
    }
    for (const l of links) l.close();
    service.close();
    rmSync(root, { recursive: true, force: true });
    row.zero = zero && new Date(zero).toISOString();
    row.external = [...external];
  }
  return row;
}

const queue = builds.flatMap(b => opt.cases.split(',').flatMap(c => Array.from({ length: Number(opt.trials) }, (_, i) => [b, c, i])));
const rows = [];
await Promise.all(Array.from({ length: Number(opt.jobs) }, async () => {
  for (let next; (next = queue.shift());) {
    const row = await trial(...next);
    rows.push(row);
    const after = ['after_tunnel_restart_b', 'after_tunnel_restart_a', 'after_daemon_restart'].filter(k => row[k]).map(k => ` ${k.slice(6)}=${JSON.stringify(Object.values(row[k]))}`).join('');
    console.error(`${row.build} ${row.case} #${row.trial} ${row.ok ? 'ok' : 'FAIL'} first=${JSON.stringify(Object.values(row.first ?? {}))} restarts=${row.first_restarts} ${JSON.stringify(row.recovery ?? row.error ?? '')}${after}`);
  }
}));
rmSync(lab, { recursive: true, force: true });
rows.sort((x, y) => x.build.localeCompare(y.build) || x.case.localeCompare(y.case) || x.trial - y.trial);
if (opt.json) writeFileSync(opt.json, rows.map(r => JSON.stringify(r) + '\n').join(''));
else console.log(JSON.stringify(rows, null, 2));
process.exitCode = rows.every(r => r.ok && !r.external.length) ? 0 : 1;
// A connection left over from a failed trial must not keep the process alive.
setTimeout(() => process.exit(), 5000).unref();
