// Three isolated daemons on this machine, loopback relay only: a root and two
// of its devices. Mistl itself never asks for vault codes, so the devices speak
// through a command that only debug builds have.
import assert from 'node:assert/strict';
import { createHash, createPrivateKey, createPublicKey, generateKeyPairSync, randomBytes, sign } from 'node:crypto';
import { existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import net from 'node:net';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { parseArgs } from 'node:util';
import { Node, freePort, linked, need, secs, sleep, tcpOpen } from './relay-lab.mjs';

const { values } = parseArgs({ options: { bin: { type: 'string', default: 'target/debug/mistl' } } });
const bin = path.resolve(values.bin);
assert(existsSync(bin), `build mistl first or use --bin (${bin})`);

const dir = mkdtempSync(path.join(tmpdir(), 'mistl-codes-'));
const passFile = path.join(dir, 'pass.txt');
writeFileSync(passFile, `${randomBytes(12).toString('hex')}\n`, { mode: 0o600 });
const relay = await freePort();
const room = `r-${randomBytes(5).toString('hex')}`;
const node = (name, options) => new Node(bin, dir, name, relay, room, `${room}-chat`, options);
const root = node('root', { nostr: true, env: { MISTL_IDENTITY_PASSPHRASE_FILE: passFile } });
const phone = node('phone');
const laptop = node('laptop');
const data = n => path.join(dir, 'dev', n.name, 'data');

/** A command that is open to local IPC only. */
function ipc(n, cmd, args) {
  const info = JSON.parse(readFileSync(path.join(data(n), 'daemon.json'), 'utf8'));
  const request = { token: info.token, channel: info.channel, instance: info.instance, ipc_version: info.ipc_version, cmd, args };
  return new Promise((resolve, reject) => {
    let text = '';
    const socket = net.connect(info.port, '127.0.0.1', () => socket.write(`${JSON.stringify(request)}\n`));
    socket.setTimeout(45000, () => socket.destroy(new Error(`${cmd}: timeout`)));
    socket.on('error', reject).on('data', chunk => {
      text += chunk;
      if (!text.includes('\n')) return;
      socket.destroy();
      const answer = JSON.parse(text);
      if (answer.ok) resolve(answer.data); else reject(new Error(answer.error));
    });
  });
}

const inbox = new Map([[phone, []], [laptop, []]]);
const say = (n, body) => ipc(n, 'escrow.vault.debug', { did: root.did, message: JSON.stringify({ t: 'mist-vault', v: 1, ...body }) });
async function heard(n) {
  const { received } = await ipc(n, 'escrow.vault.debug', {});
  inbox.get(n).push(...received.map(text => JSON.parse(text)));
  return inbox.get(n);
}
/** The first message to `n` that matches, removed from its inbox. */
const answer = (n, what, match, ms = 30000) => need(what, async () => {
  const all = await heard(n);
  const at = all.findIndex(match);
  return at >= 0 && all.splice(at, 1)[0];
}, ms);
const codes = (n, what, match = () => true) => answer(n, what, m => m.type === 'codes' && match(m));
const hello = (n, set) => say(n, { type: 'hello', at: set?.at ?? null, code: set?.code ?? null });
const filesWith = text => readdirSync(path.join(data(root), 'identity'), { recursive: true, withFileTypes: true })
  .filter(f => f.isFile() && readFileSync(path.join(f.parentPath, f.name), 'utf8').includes(text)).length;

/** A correctly signed first head for a new slot. Its content exists nowhere. */
function newHead() {
  const { privateKey } = generateKeyPairSync('ed25519');
  const head = {
    v: 1, type: 'tc-escrow-head', slot: randomBytes(16).toString('hex'), seq: 1, parent: null,
    cid: 'bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku', size: 1,
    sha256: createHash('sha256').update('x').digest('hex'), comp: 'none', schema: 'test/1',
    writer: createPublicKey(createPrivateKey(privateKey.export({ type: 'pkcs8', format: 'pem' }))).export({ format: 'jwk' }).x, at: Date.now(),
  };
  const sorted = Object.fromEntries(Object.entries(head).sort(([a], [b]) => (a < b ? -1 : 1)));
  head.sig = sign(null, Buffer.from(`tc-escrow/v1/head\n${JSON.stringify(sorted)}`), privateKey).toString('base64url');
  return head;
}
const nodeOf = async (n, other) => (await n.call('topology.status')).room_peers.flatMap(r => r.peers).find(p => p.did === other.did);
async function put(n, vault) {
  const peer = await nodeOf(n, root);
  const head = newHead();
  return ipc(n, 'escrow.client.request', { room: vault, peer: peer.node_id, request: { v: 1, type: 'escrow_put', id: 'x', head } });
}

try {
  for (const n of [root, phone, laptop]) await n.prepare();
  await root.start();
  await need('loopback relay', () => tcpOpen(relay));
  await Promise.all([phone.start(), laptop.start()]);
  for (const n of [phone, laptop]) await root.call('key.delegate', { leaf: n.did, uses: ['escrow'], kind: 'native' });
  await need('the nodes to connect', async () => await linked(root, phone) && await linked(root, laptop));

  await hello(phone);
  const first = await codes(phone, 'the first code');
  assert.match(first.code, /^tcv1-[a-z2-7]{26}$/);
  assert.deepEqual(first.previous, []);
  await hello(phone, first);
  await hello(laptop);
  assert.equal((await codes(laptop, 'the code of the second device')).code, first.code);
  const shown = async () => JSON.parse(await root.cli('escrow', 'vault'));
  const vault = (await shown()).room;
  await need('the vault room', async () => (await root.call('escrow.status')).rooms.some(r => r.room === vault && r.joined));
  assert(!JSON.stringify([await shown(), await root.call('escrow.status')]).includes('tcv1-'), 'a code was shown');
  assert(!readFileSync(path.join(dir, 'root.log'), 'utf8').includes('tcv1-'), 'a code was logged');
  console.log('ok  both devices get one code; its room is open without a restart');

  const own = { at: null, code: `tcv1-${'c'.repeat(25)}a` };
  await hello(laptop, own);
  const joined = await codes(phone, 'the set with the code of the laptop', m => m.previous.length === 1);
  assert.deepEqual(joined.previous, [{ code: own.code, sealed: false }]);
  await hello(phone, joined);
  console.log('ok  a code the laptop had is kept and told to the other device');

  const item = `tce-${randomBytes(12).toString('hex')}`;
  await say(phone, { type: 'host', rooms: [item] });
  assert.deepEqual((await answer(phone, 'the hosted room', m => m.type === 'hosted')).rooms, [{ room: item, state: 'ready' }]);
  console.log('ok  the room of a single item is hosted on request');

  const before = await put(laptop, vault);
  assert.equal(before.type, 'escrow_error');
  assert.notEqual(before.code, 'forbidden', 'the vault takes writes (this one has no content to fetch)');

  // Protected with the root key, and back after a crash.
  assert.equal(filesWith(first.code), 1);
  await root.cli('key', 'protect', '--method', 'passphrase', '--yes');
  assert.equal(filesWith('tcv1-'), 0, 'a code is still in a plain file');
  await root.stop('SIGKILL');
  await root.start();
  await need('the nodes to connect again', async () => await linked(root, phone) && await linked(root, laptop), 90000);
  await heard(phone); inbox.set(phone, []);
  await need('an answer after the restart', async () => { await hello(phone); await sleep(1500); return (await heard(phone)).some(m => m.type === 'codes'); });
  const again = await codes(phone, 'the code after the restart');
  assert.equal(again.code, first.code);
  assert.equal(filesWith('tcv1-'), 0);
  console.log('ok  protected along with the root key, unchanged after a crash');

  await heard(laptop); inbox.set(laptop, []);
  const from = Date.now();
  await root.cli('key', 'revoke-device', laptop.did);
  const next = await codes(phone, 'the new code', m => m.code !== first.code);
  assert(next.at > again.at);
  assert.deepEqual(next.previous, [{ code: first.code, sealed: true }, { code: own.code, sealed: true }]);
  console.log(`ok  the remaining device got a new code ${secs(from)} s after the removal`);
  await hello(laptop, first);
  await hello(laptop);
  assert.equal((await put(laptop, vault)).code, 'forbidden');
  await sleep(3000);
  assert.deepEqual(await heard(laptop), [], 'the removed device was answered');
  // No answer until the root had a minute since its restart to find other providers.
  const heads = await need('the heads of the old vault', async () => {
    await say(phone, { type: 'check', room: vault, slots: ['0'.repeat(32)] });
    await sleep(2000);
    return (await heard(phone)).find(m => m.type === 'heads');
  }, 120000);
  assert.deepEqual(heads, { t: 'mist-vault', v: 1, type: 'heads', room: vault, heads: [{ slot: '0'.repeat(32), head: null }] });
  await hello(phone, next);
  await need('the confirmation', async () => (await shown()).received.some(d => d.did === phone.did && d.current));
  assert.equal(filesWith('tcv1-'), 0);
  console.log('ok  the removed device gets no code and cannot write to the old vault');
} catch (error) {
  console.error('FAIL', error);
  process.exitCode = 1;
} finally {
  await Promise.all([root.stop(), phone.stop(), laptop.stop()]);
  if (process.exitCode) for (const n of ['root', 'phone', 'laptop']) console.error(n, readFileSync(path.join(dir, `${n}.log`), 'utf8').split('\n').filter(l => /WARN|ERROR|vault|escrow/.test(l)).slice(-15).join('\n'));
  rmSync(dir, { recursive: true, force: true });
}
