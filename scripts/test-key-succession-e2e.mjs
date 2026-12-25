// Three isolated daemons on this machine, loopback relay only: a root, its
// device and a fresh instance. Creates a spare key, loses the root, takes over
// on the fresh instance and brings the device back. Takes a few minutes: the
// spare key reaches the device with the next state record.
import assert from 'node:assert/strict';
import { randomBytes } from 'node:crypto';
import { existsSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { parseArgs } from 'node:util';
import { Node, freePort, linked, need, sleep, tcpOpen } from './relay-lab.mjs';

const { values } = parseArgs({ options: { bin: { type: 'string', default: 'target/debug/mistl' } } });
const bin = path.resolve(values.bin);
assert(existsSync(bin), `build mistl first or use --bin (${bin})`);

const dir = mkdtempSync(path.join(tmpdir(), 'mistl-succession-'));
const relayPort = await freePort();
const room = `r-${randomBytes(5).toString('hex')}`;
// The relay runs in a daemon of its own, so it survives the loss of the root.
const relay = new Node(bin, dir, 'relay', relayPort, `${room}-other`, `${room}-other-chat`, { nostr: true });
const node = name => new Node(bin, dir, name, relayPort, room, `${room}-chat`);
const root = node('root'), device = node('device'), fresh = node('fresh');
const all = [root, device, fresh, relay];
const spareFile = path.join(dir, 'spare.json');
const passphrase = ['--passphrase', randomBytes(12).toString('hex')];
const held = async () => (await device.call('authz.cap.list')).held;

try {
  for (const n of all) await n.prepare();
  await relay.start();
  await need('loopback relay', () => tcpOpen(relayPort));
  await root.start(); await device.start();
  await need('root and device to connect', () => linked(root, device));
  const { grants } = await root.call('key.delegate', { leaf: device.did, uses: ['chat', 'profile', 'ai', 'escrow'], kind: 'native' });
  // Holding them is what makes the device follow the records of this root.
  for (const cap of grants) await device.call('authz.cap.import', { cap });

  await root.cli('key', 'next', 'create', '--out', spareFile, ...passphrase);
  assert.equal((await root.call('key.state')).own.spare, 'set');
  await need('the device to see the commitment', async () => {
    const own = (await root.call('key.state')).own;
    const seen = (await device.call('key.state')).others.find(o => o.root === root.did);
    return !own.queued && seen?.seq === own.seq;
  }, 180000);
  const previous = root.did;
  await root.stop();
  console.log('ok  spare key created, root lost');

  await fresh.start();
  const take = ['key', 'succeed', spareFile, '--previous', previous, ...passphrase];
  await fresh.cli(...take);
  assert.equal((await fresh.call('key.did')).did, fresh.did, 'the preview changed nothing');
  await fresh.cli(...take, '--yes');
  await fresh.stop(); await fresh.start();
  assert.notEqual(fresh.did, previous);
  assert.equal((await fresh.call('key.state')).own.predecessor.root, previous);
  console.log('ok  took over on a fresh instance');

  await need('fresh and device to connect', () => linked(fresh, device), 120000);
  await need('the devices of the previous root', async () =>
    (await fresh.call('key.succeed.devices')).devices.some(d => d.did === device.did), 180000);
  const restored = await fresh.call('key.succeed.restore', { devices: [device.did] });
  assert.deepEqual(restored.restored, [device.did]);
  const issued = async () => (await held()).filter(g => JSON.stringify(g).includes(fresh.did));
  await need('the new grants on the device', async () => (await issued()).length === 4, 180000);
  await sleep(3000);
  assert.equal((await issued()).length, 4, 'sent once');
  console.log('ok  device restored with new grants');
} finally {
  await Promise.all(all.map(n => n.stop()));
  rmSync(dir, { recursive: true, force: true });
}
