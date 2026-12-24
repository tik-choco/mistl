// Two Chromium pages that cannot connect to each other must reach one another
// through a daemon with `[peer_relay]`, using mistlib's unchanged public API.
// Everything runs on this machine; signaling is the daemon's own Nostr relay.
// Usage, with playwright and an unpacked `npm pack @tik-choco/mistlib@<version>`:
//   node scripts/test-peer-relay-e2e.mjs --playwright <node_modules/playwright> \
//     --mistlib <package dir> [--bin target/debug/mistl]
import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { readFile } from 'node:fs/promises';
import { createRequire } from 'node:module';
import { createServer } from 'node:http';
import { randomBytes } from 'node:crypto';
import { tmpdir } from 'node:os';
import { parseArgs } from 'node:util';
import path from 'node:path';
import { Node, freePort, need, sleep, secs } from './relay-lab.mjs';

const { values: args } = parseArgs({ options: {
  playwright: { type: 'string' }, mistlib: { type: 'string' },
  bin: { type: 'string', default: 'target/debug/mistl' } } });
assert(args.playwright && args.mistlib, '--playwright and --mistlib are required');
const { chromium } = createRequire(import.meta.url)(path.resolve(args.playwright));
const lib = path.resolve(args.mistlib);

// Pages publish only mDNS (`.local`) candidates and daemons publish addresses,
// so ignoring the former blocks exactly the pair of pages.
function blockPages() {
  const Base = window.RTCPeerConnection;
  const local = line => /^(a=)?candidate:.*\.local /.test(line);
  window.RTCPeerConnection = class extends Base {
    addIceCandidate(candidate, ...rest) {
      return local(candidate?.candidate || '') ? Promise.resolve() : super.addIceCandidate(candidate, ...rest);
    }
    setRemoteDescription(description, ...rest) {
      const sdp = description?.sdp?.split('\r\n').filter(line => !local(line)).join('\r\n');
      return super.setRemoteDescription(sdp ? { type: description.type, sdp } : description, ...rest);
    }
  };
}

const root = mkdtempSync(path.join(tmpdir(), 'mistl-peer-relay-'));
const room = `peer-relay-${randomBytes(6).toString('hex')}`;
const signaling = await freePort();
const daemon = new Node(path.resolve(args.bin), root, 'relay', signaling);
const web = createServer(async (req, res) => {
  const file = path.resolve(lib, `.${new URL(req.url, 'http://localhost').pathname}`);
  if (req.url === '/') return res.setHeader('content-type', 'text/html').end('<!doctype html>');
  const data = file.startsWith(lib + path.sep) ? await readFile(file).catch(() => null) : null;
  if (!data) return res.writeHead(404).end();
  res.setHeader('content-type', file.endsWith('.wasm') ? 'application/wasm' : 'text/javascript').end(data);
});
await new Promise(done => web.listen(0, '127.0.0.1', done));

let browser;
async function page(node) {
  const context = await browser.newContext();
  await context.addInitScript(blockPages);
  const tab = await context.newPage();
  await tab.goto(`http://127.0.0.1:${web.address().port}/`);
  await tab.evaluate(async ({ node, room, relay }) => {
    const m = window.m = await import('/mistlib_wasm.js');
    await m.default();
    window.log = [];
    m.register_event_callback((kind, from, data) => {
      if (kind === m.MistEvent.PeerConnected) window.log.push(['up', from]);
      if (kind === m.MistEvent.Raw) window.log.push(['raw', from, new TextDecoder().decode(data)]);
    });
    // The signaling namespace every tik-choco app and mistl use.
    if (!m.init_with_config(node, JSON.stringify({ iceServers: [], signaling: { mode: 'nostr', nostr: {
      relays: [relay], inviteSalt: 'tik-choco-v1', inviteCode: 'tik-choco-public-v1' } } }))) throw new Error('config rejected');
    await m.join_room_async(room);
  }, { node, room, relay: `ws://127.0.0.1:${signaling}` });
  return {
    node,
    log: () => tab.evaluate(() => window.log),
    send: (to, text) => tab.evaluate(({ room, to, text }) =>
      window.m.send_message_in_room(room, to, new TextEncoder().encode(text), 0), { room, to, text }),
    via: async peer => (await tab.evaluate(() => JSON.parse(window.m.get_stats()).peerRelay.relayedPeers))
      .find(entry => entry.id === peer)?.via,
  };
}
const sees = async (a, b) => (await a.log()).some(([kind, from]) => kind === 'up' && from === b.node);

let failure;
try {
  await daemon.prepare();
  await daemon.start();
  browser = await chromium.launch();
  const id = name => `${name}-${randomBytes(6).toString('hex')}`;
  const [a, b] = [await page(id('a')), await page(id('b'))];

  // Longer than the 5 s after which an endpoint looks for a relay.
  await sleep(12000);
  assert(!await sees(a, b) && !await sees(b, a), 'the pages must not connect directly');
  assert.equal((await daemon.call('topology.status')).modules.peer_relay, null);
  console.log('relay off: pages not connected after 12 s');

  const { did } = daemon;
  await daemon.call('config.set', { path: 'peer_relay.rooms', value: [room] });
  const saved = await daemon.call('config.set', { path: 'peer_relay.enabled', value: true });
  assert.equal(saved.applies, 'auto restart');
  const changed = Date.now();
  await need('daemon restart joins the room', async () => {
    const status = JSON.parse(await daemon.exec(5000, ['daemon', 'status']));
    if (status.pid === daemon.child.pid) return false;
    daemon.child = { pid: status.pid, exitCode: null, signalCode: null, kill: signal => process.kill(status.pid, signal) };
    daemon.exited = need('daemon exit', () => { try { process.kill(status.pid, 0); return false; } catch { return true; } }, 25000);
    await daemon.login();
    return true;
  }, 30000);
  assert.equal(daemon.did, did);
  await need('pages connect through the daemon', async () => await sees(a, b) && await sees(b, a), 45000);
  console.log(`relay on: pages connected ${secs(changed)} s after the setting was saved`);

  const count = 200, expected = Array.from({ length: count }, (_, i) => `m${i}`);
  const texts = async (to, from) => (await to.log()).filter(([kind, f]) => kind === 'raw' && f === from.node).map(e => e[2]);
  for (const text of expected) await Promise.all([a.send(b.node, text), b.send(a.node, text)]);
  await need('all messages arrive', async () => (await texts(a, b)).length >= count && (await texts(b, a)).length >= count, 20000);
  await sleep(500); // late duplicates
  assert.deepEqual(await texts(a, b), expected);
  assert.deepEqual(await texts(b, a), expected);
  const topology = await daemon.call('topology.status');
  const relay = topology.modules.peer_relay;
  assert.equal(await a.via(b.node), topology.self.node_id);
  assert.deepEqual(relay.rooms.map(r => [r.room, r.join_state]), [[room, 'joined']]);
  await need('the daemon counts the circuit', async () => {
    const now = (await daemon.call('topology.status')).modules.peer_relay;
    return now.circuits === 1 && now.forwarded_bytes > 0;
  }, 10000);
  console.log(`relayed ${count} messages each way, complete and in order`);
} catch (error) { failure = error; }
finally {
  await browser?.close();
  web.close(); web.closeAllConnections();
  await daemon.stop().catch(() => {});
  if (failure) console.error(`state kept in ${root}`);
  else rmSync(root, { recursive: true, force: true });
}
if (failure) { console.error(failure); process.exit(1); }
console.log('PASS');
