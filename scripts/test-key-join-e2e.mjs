// Three isolated daemons on this machine, loopback relay only: a root, a second
// mistl that joins it, and a third that allows only the root's DID. The second
// gets a tunnel as the root's device, until the root revokes it.
import assert from 'node:assert/strict';
import { randomBytes } from 'node:crypto';
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { parseArgs } from 'node:util';
import { Node, echo, freePort, linked, need, sleep, tcpOpen } from './relay-lab.mjs';

const { values } = parseArgs({ options: { bin: { type: 'string', default: 'target/debug/mistl' } } });
const bin = path.resolve(values.bin);
assert(existsSync(bin), `build mistl first or use --bin (${bin})`);

const dir = mkdtempSync(path.join(tmpdir(), 'mistl-join-'));
const relay = await freePort();
const room = `r-${randomBytes(5).toString('hex')}`;
const node = (name, options) => new Node(bin, dir, name, relay, room, `${room}-chat`, options);
const root = node('root', { nostr: true });
const second = node('second');
const third = node('third');
const server = createServer(s => s.on('error', () => {}).pipe(s));
const configs = n => ['dev', 'beta', 'stable'].map(c => path.join(dir, c, n.name, 'config/config.toml'));

try {
  await new Promise(r => server.listen(0, '127.0.0.1', r));
  for (const n of [root, second, third]) await n.prepare();
  await root.start();
  await need('loopback relay', () => tcpOpen(relay));
  await second.start();

  const uses = ['chat', 'profile', 'ai', 'escrow', 'tunnel'];
  const { code } = await root.call('key.pair.start', { uses: ['tunnel'] });
  await second.call('key.join.start', { code, uses: ['chat'] });
  const refused = await need('the refusal', async () => {
    const answer = await second.call('key.join.status');
    return answer.status !== 'waiting' && answer;
  }, 90000);
  assert.equal(refused.status, 'failed');
  assert.match(refused.error, /refused/);
  assert.equal((await root.call('key.pair.status')).status, 'waiting');
  console.log('ok  refused at once when no requested use is allowed; the code stays valid');

  const { code: wider } = await root.call('key.pair.start', { uses });
  assert.equal((await second.call('key.join.start', { code: wider, uses })).status, 'waiting');
  const joined = await need('the second to join', async () => {
    const answer = await second.call('key.join.status');
    return answer.status !== 'waiting' && answer;
  }, 90000);
  assert.equal(joined.status, 'joined', joined.error);
  assert.equal((await second.call('key.did')).member_of, root.did);
  assert.equal((await second.call('authz.cap.list')).held.length, uses.length);
  const listed = (await root.cli('key', 'devices')).split('\n').find(line => line.includes(second.did));
  assert.match(listed ?? '', /native/);
  await assert.rejects(second.call('key.delegate', { leaf: root.did }), /root mistl/);
  await assert.rejects(second.call('key.pair.start'), /root mistl/);
  console.log('ok  joined: listed as native, cannot issue');

  // The third trusts the root's DID only.
  for (const file of configs(third)) {
    const toml = readFileSync(file, 'utf8')
      .replace('auto_accept = true', `auto_accept = false\nallow_peers = ["${root.did}"]`);
    writeFileSync(file, toml, { mode: 0o600 });
  }
  await third.start();
  await need('the nodes to connect', async () => await linked(second, third) && await linked(root, third));

  const target = server.address().port;
  const port = await freePort();
  await third.cli('tunnel', 'serve', String(target));
  await second.cli('tunnel', 'connect', room, `${port}:${target}`);
  await need('the tunnel of the second', () => echo(port));
  console.log('ok  the third accepts the second as the root');

  await root.cli('key', 'revoke-device', second.did);
  // Each echo is a new connection, so it is authorized again.
  await need('the third to refuse the second', async () => !(await echo(port)), 90000);
  await sleep(5000);
  assert.equal(await echo(port), false, 'the revoked device still connects');
  assert(await linked(root, third), 'the root is unaffected');
  console.log('ok  refused after the root revoked the second');
} catch (error) {
  console.error('FAIL', error);
  process.exitCode = 1;
} finally {
  await Promise.all([root.stop(), second.stop(), third.stop()]);
  server.close();
  rmSync(dir, { recursive: true, force: true });
}
