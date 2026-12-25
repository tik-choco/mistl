// Two isolated daemons on this machine, loopback relay only: the root that
// issued the grants and a device that was away. Moves the recorded expiry back
// instead of waiting for weeks, then checks what the device gets on connecting.
import assert from 'node:assert/strict';
import { randomBytes } from 'node:crypto';
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { parseArgs } from 'node:util';
import { Node, freePort, linked, need, secs, sleep, tcpOpen } from './relay-lab.mjs';

const { values } = parseArgs({ options: { bin: { type: 'string', default: 'target/debug/mistl' } } });
const bin = path.resolve(values.bin);
assert(existsSync(bin), `build mistl first or use --bin (${bin})`);
const DAY = 86_400_000;
const uses = ['chat', 'profile', 'ai', 'escrow', 'tunnel'];

async function lab(name, awayDays, run) {
  const dir = mkdtempSync(path.join(tmpdir(), 'mistl-grants-'));
  const relay = await freePort();
  const room = `r-${randomBytes(5).toString('hex')}`;
  const root = new Node(bin, dir, 'root', relay, room, `${room}-chat`, { nostr: true });
  const device = new Node(bin, dir, 'device', relay, room, `${room}-chat`);
  const file = () => ['dev', 'beta', 'stable'].map(c => path.join(dir, c, 'root/data/identity/grants.json')).find(existsSync);
  try {
    await root.prepare(); await device.prepare();
    await root.start();
    await need('loopback relay', () => tcpOpen(relay));
    await device.start();
    await root.call('key.delegate', { leaf: device.did, uses, kind: 'native' });
    await device.stop(); await root.stop();
    const saved = JSON.parse(readFileSync(file(), 'utf8'));
    for (const { grant } of saved.grants) {
      const back = grant.exp - (Date.now() - awayDays * DAY);
      grant.exp -= back; grant.nbf -= back;
    }
    writeFileSync(file(), JSON.stringify(saved), { mode: 0o600 });
    await root.start();
    const issued = () => JSON.parse(readFileSync(file(), 'utf8')).grants.filter(g => g.grant.exp > Date.now());
    const held = async () => (await device.call('authz.cap.list')).held;
    await run({ root, device, issued, held });
    console.log(`ok  ${name}`);
  } finally {
    await Promise.all([root.stop(), device.stop()]);
    rmSync(dir, { recursive: true, force: true });
  }
}

const nothing = async ({ root, device, issued }) => {
  await device.start();
  await need('the two to connect', () => linked(root, device));
  await sleep(8000);
  assert.deepEqual(issued(), []);
};

// A tunnel grant that expired five days ago. The device really holds one: a
// short-lived grant it imported, with the root's record of it moved back.
async function reopenLab(name, { revoked, joined } = {}) {
  const dir = mkdtempSync(path.join(tmpdir(), 'mistl-reopen-'));
  const relay = await freePort();
  const room = `r-${randomBytes(5).toString('hex')}`;
  const root = new Node(bin, dir, 'root', relay, room, `${room}-chat`, { nostr: true });
  const device = new Node(bin, dir, 'device', relay, room, `${room}-chat`);
  const file = () => ['dev', 'beta', 'stable'].map(c => path.join(dir, c, 'root/data/identity/grants.json')).find(existsSync);
  const valid = async () => (await device.call('authz.cap.list')).held.filter(g => g.use === 'tunnel' && g.exp > Date.now());
  try {
    await root.prepare(); await device.prepare();
    await root.start();
    await need('loopback relay', () => tcpOpen(relay));
    await device.start();
    const { grants: [grant] } = await root.call('key.delegate', { leaf: device.did, uses: ['tunnel'], ttl: '10s', kind: 'native' });
    // Before half of the lifetime is over, so that nothing is renewed.
    await root.stop();
    await device.call('authz.cap.import', { cap: grant });
    await sleep(11000);
    const saved = JSON.parse(readFileSync(file(), 'utf8'));
    for (const { grant } of saved.grants) {
      grant.exp = Date.now() - 5 * DAY; grant.nbf = grant.exp - DAY;
    }
    writeFileSync(file(), JSON.stringify(saved), { mode: 0o600 });
    if (joined) {
      // The root has since become a device of some other mistl.
      const marker = { v: 1, root: device.did, joined_at: Date.now() };
      writeFileSync(path.join(path.dirname(file()), 'root.json'), JSON.stringify(marker), { mode: 0o600 });
    }
    await root.start();
    if (revoked) await root.cli('key', 'revoke-device', device.did);
    await need('the two to connect', () => linked(root, device));
    let answer;
    await need('the reopen request to be sent', async () => {
      answer = await device.cli('key', 'reopen').catch(() => '');
      return answer !== '';
    });
    const waiting = await root.cli('key', 'reopen-requests');
    if (revoked || joined) {
      assert.match(answer, joined ? /cannot reopen|unavailable/i : /No answer/);
      assert.match(waiting, /no reopen requests/);
      assert.deepEqual(await valid(), []);
    } else {
      assert.match(answer, /Waiting for approval/);
      const row = waiting.split('\n').find(line => line.includes(device.did));
      assert(row, waiting);
      await root.cli('key', 'reopen-approve', row.split('\t')[0]);
      await need('the tunnel grant on the device', async () => (await valid()).length === 1, 10000);
    }
    console.log(`ok  ${name}`);
  } finally {
    await Promise.all([root.stop(), device.stop()]);
    rmSync(dir, { recursive: true, force: true });
  }
}

const results = await Promise.allSettled([
  reopenLab('tunnel expired 5 days ago: reopened after approval'),
  reopenLab('tunnel of a revoked device: nothing happens', { revoked: true }),
  reopenLab('tunnel of a root that joined another mistl: unavailable', { joined: true }),
  lab('29 days: chat, profile and escrow come back within seconds, once', 29, async ({ root, device, issued, held }) => {
    // The root's minute timer has just run, so a quick answer is not its doing.
    await device.start();
    await need('the two to connect', () => linked(root, device));
    const from = Date.now();
    await need('grants on the device', async () => (await held()).length === 3, 10000);
    console.log(`    received ${secs(from)} s after the connection showed up`);
    assert.deepEqual(issued().map(g => g.grant.use).sort(), ['chat', 'escrow', 'profile']);
    const ids = issued().map(g => g.grant.id).sort();
    for (let i = 0; i < 3; i++) {
      await device.stop(); await device.start();
      await need('the two to connect again', () => linked(root, device));
    }
    await sleep(3000);
    assert.deepEqual(issued().map(g => g.grant.id).sort(), ids, 'reconnecting issued more');
  }),
  lab('31 days: nothing comes back', 31, nothing),
  lab('revoked device: nothing comes back', 5, async t => {
    await t.root.cli('key', 'revoke-device', t.device.did);
    await nothing(t);
  }),
]);
for (const r of results) if (r.status === 'rejected') { console.error('FAIL', r.reason); process.exitCode = 1; }
