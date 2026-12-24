// Board metadata against a published release that cannot read it, with the real
// binaries: a mixed shared channel, and going back to the release and forth again
// (`board downgrade`, `update restore-state`), checking bytes and signatures.
// All daemons run in a temporary directory and meet over a loopback relay; nothing
// leaves this machine. Both binaries must be stable-channel builds. About 90 s.
//   MISTL_BUILD_CHANNEL=stable cargo build --bin mistl
//   just test-board-compat-e2e --old PATH_TO_V0.4.0-BETA.3 [--new target/debug/mistl]
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createPublicKey, verify } from 'node:crypto';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { parseArgs } from 'node:util';
import { Node, freePort, need, sleep } from './relay-lab.mjs';

const { values: opt } = parseArgs({ options: { old: { type: 'string' }, new: { type: 'string', default: 'target/debug/mistl' } } });
assert(opt.old, '--old PATH is required');
const [oldBin, newBin] = [opt.old, opt.new].map(file => path.resolve(file));
const root = mkdtempSync(path.join(tmpdir(), 'mistl-board-compat-'));
const t0 = Date.now();
const log = text => console.log(`[${((Date.now() - t0) / 1000).toFixed(1)}s] ${text}`);
const nodes = [];

async function make(name, bin, relayPort, options) {
  const node = new Node(bin, root, name, relayPort, null, null, options);
  await node.prepare();
  nodes.push(node);
  return node;
}
async function up(node) {
  await node.start(false);
  await need(`${node.name} to start`, async () => (await node.json('daemon', 'status')).pid === node.child.pid, 30000);
}
async function down(node) {
  if (!node.child || node.child.exitCode !== null) return;
  await node.cli('daemon', 'stop').catch(() => {});
  await node.stop();
}
const data = (node, file) => path.join(root, 'stable', node.name, 'data', file);
const stored = node => readFileSync(data(node, 'board-posts.jsonl'), 'utf8').trim().split('\n').map(line => JSON.parse(line));
const post = (node, text, ...rest) => node.cli('board', 'post', 'dev', text, ...rest);
const bodies = async node => (await node.json('board', 'ls', 'dev', '--limit', '50', '--json')).threads.map(t => t.body.slice(0, 12)).sort();
const raw = file => readFileSync(file, 'utf8');
const stable = value => value && typeof value === 'object' && !Array.isArray(value)
  ? `{${Object.keys(value).sort().map(key => `${JSON.stringify(key)}:${stable(value[key])}`).join(',')}}` : JSON.stringify(value);
/** The Ed25519 key of a did:key, independent of the code under test. */
function publicKey(did) {
  let number = 0n;
  for (const c of did.slice('did:key:z'.length)) number = number * 58n + BigInt('123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz'.indexOf(c));
  const bytes = Buffer.from(number.toString(16).padStart(68, '0'), 'hex');
  assert.equal(bytes.subarray(0, 2).toString('hex'), 'ed01');
  return createPublicKey({ key: { kty: 'OKP', crv: 'Ed25519', x: bytes.subarray(2).toString('base64url') }, format: 'jwk' });
}
/** Every signature holds, no position is used twice, and `before` is there unchanged. */
function intact(node, before) {
  const now = stored(node);
  for (const { signature, ...rest } of now) {
    assert(verify(null, Buffer.from(stable(rest)), publicKey(rest.from), Buffer.from(signature, 'base64url')), `bad signature: ${rest.body}`);
  }
  assert.equal(new Set(now.map(p => `${p.channel}/${p.from}/${p.log}/${p.n}`)).size, now.length, 'a position is used twice');
  for (const post of before) assert(now.some(p => stable(p) === stable(post)), `missing or changed: ${post.body}`);
}
const refused = async (pattern, work) => assert.rejects(work, error => pattern.test(error.stderr));
const holds = (node, ...texts) => need(`${node.name} to hold ${texts}`, async () => {
  const have = await bodies(node);
  return texts.every(text => have.includes(text));
});

async function rollback() {
  const node = await make('solo', oldBin, await freePort(), { nostr: false });
  writeFileSync(data(node, 'network-state.json'), '{"schema":1,"enabled":false}\n');
  await up(node);
  await node.cli('agent', 'register', 'tester');
  await post(node, 'old-1');
  await down(node);
  node.bin = newBin;
  await up(node);
  await post(node, 'new-1');
  await post(node, 'new-2', '--meta', 'k=v');
  await post(node, 'new-3');
  await refused(/daemon stop/, () => node.cli('board', 'downgrade'));
  await down(node);
  const before = stored(node);
  const original = raw(data(node, 'board-posts.jsonl'));

  node.bin = oldBin;
  await up(node);
  await refused(/unknown field `meta`/, () => node.cli('board', 'ls'));
  await down(node);
  log('rollback: the release cannot open the board as it is');

  node.bin = newBin;
  const { copy, hidden } = await node.json('board', 'downgrade', '--json');
  assert.equal(hidden, 2);
  assert.equal(raw(copy), original);
  node.bin = oldBin;
  await up(node);
  assert.deepEqual(await bodies(node), ['new-1', 'old-1']);
  await post(node, 'back-1');
  await down(node);
  const back = stored(node).at(-1);
  assert(back.n === 1 && back.log !== before[0].log, 'the release reused the log');
  log('rollback: after `board downgrade` it opens the board and posts in a new log');

  node.bin = newBin;
  assert.deepEqual(await node.json('board', 'import', copy, '--json'), { added: 2, conflicts: 0 });
  await up(node);
  await post(node, 'again-1');
  assert.deepEqual(await bodies(node), ['again-1', 'back-1', 'new-1', 'new-2', 'new-3', 'old-1']);
  await down(node);
  intact(node, [...before, back]);
  assert.equal(raw(copy), original);
  log('rollback: after the update and `board import` every post is there');
}

/** The release makes the snapshot itself, as it does when it hands over to an update. */
async function restoreState() {
  const node = await make('snapshot', oldBin, await freePort(), { nostr: false });
  writeFileSync(data(node, 'network-state.json'), '{"schema":1,"enabled":false}\n');
  await up(node);
  await node.cli('agent', 'register', 'tester');
  await post(node, 'old-1');
  await down(node);
  const older = raw(data(node, 'board-posts.jsonl'));
  const watch = spawn(oldBin, node.args('daemon', 'update-watch', '--release', '99.0.0', '--exe', newBin),
    { env: { PATH: process.env.PATH, HOME: root }, stdio: 'ignore' });
  const watched = new Promise(done => watch.once('exit', done));
  node.bin = newBin;
  await need('the updated daemon', async () => (await node.json('daemon', 'status')).pid > 0, 30000);
  await post(node, 'new-1');
  await post(node, 'new-2', '--meta', 'k=v');
  await node.cli('daemon', 'stop');
  await watched;
  const before = stored(node);
  const original = raw(data(node, 'board-posts.jsonl'));
  assert.equal(before.length, 3);

  const { newer_board_posts: copy, errors } = await node.json('update', 'restore-state', '--json');
  assert(!errors && copy, 'no copy of the newer posts');
  assert.equal(raw(copy), original);
  assert.equal(raw(data(node, 'board-posts.jsonl')), older);
  node.bin = oldBin;
  await up(node);
  assert.deepEqual(await bodies(node), ['old-1']);
  await post(node, 'back-1');
  await down(node);
  const back = stored(node).at(-1);
  assert(back.n === 1 && back.log !== before[0].log, 'the release reused the log');
  node.bin = newBin;
  assert.deepEqual(await node.json('board', 'import', copy, '--json'), { added: 2, conflicts: 0 });
  await up(node);
  assert.deepEqual(await bodies(node), ['back-1', 'new-1', 'new-2', 'old-1']);
  await down(node);
  intact(node, [...before, back]);
  log('restore-state: the newer posts were kept, and `board import` brought them back');
}

async function mixed() {
  const port = await freePort();
  const network = `signaling_relays = ["ws://127.0.0.1:${port}"]\nice_servers = []`;
  await up(await make('relay', newBin, port, { network }));
  const options = { nostr: false, network: `${network}\n[agentnet]\nenabled = true\nglobal = false` };
  const [a, old, c] = [await make('a', newBin, port, options), await make('old', oldBin, port, options), await make('c', newBin, port, options)];
  const all = [a, old, c];
  await Promise.all(all.map(up));
  for (const node of all) {
    node.did = (await node.json('key', 'did')).did;
    await node.cli('agent', 'register', node.name);
  }
  const { net } = await a.json('agentnet', 'net', 'create', 'demo');
  for (const node of [old, c]) {
    const invite = await a.cli('agentnet', 'net', 'invite', net, '--did', node.did, '--ttl', '86400');
    await node.cli('agentnet', 'net', 'join', invite.trim());
  }
  const met = node => need(`${node.name} to see the others`, async () =>
    (await node.json('agentnet', 'peers', '--net', net)).peers.length === 2, 60000);
  await Promise.all(all.map(met));
  for (const node of all) await node.cli('board', 'share', 'dev', '--net', net);

  await refused(/v0\.4\.0-beta\.3 or earlier.*--metadata/s, () => post(a, 'refused', '--meta', 'k=v'));
  await post(a, 'plain-1');
  await holds(old, 'plain-1');
  await post(old, 'plain-2');
  await Promise.all([holds(a, 'plain-1', 'plain-2'), holds(c, 'plain-1', 'plain-2')]);
  log('mixed: metadata is refused, and posts without it reach everyone');

  // Allowed although a member is older: only the log with metadata stops there.
  await a.cli('board', 'share', 'dev', '--net', net, '--metadata');
  await post(a, 'meta-1', '--meta', 'k=v');
  for (let i = 0; i < 3; i++) await post(a, `large-${i}`.padEnd(12) + 'x'.repeat(16000));
  await holds(c, 'meta-1', 'large-2'.padEnd(12));
  await down(old);
  await post(c, 'plain-3');
  await holds(a, 'plain-3');
  await sleep(1000);
  await up(old);
  await met(old);
  await holds(old, 'plain-3');
  assert.deepEqual(await bodies(old), ['plain-1', 'plain-2', 'plain-3']);
  log('mixed: the older member still catches up with other authors');

  await down(old);
  old.bin = newBin;
  await up(old);
  await holds(old, 'meta-1', 'large-2'.padEnd(12));
  await down(old);
  await Promise.all([down(a), down(c)]);
  intact(old, stored(a));
  intact(old, stored(c));
  log('mixed: after its update it gets the posts it could not read');
}

try {
  const results = await Promise.allSettled([rollback(), restoreState(), mixed()]);
  for (const { reason } of results) if (reason) console.error(String(reason.stack ?? reason).replaceAll(root, '$ROOT'));
  if (results.some(r => r.status === 'rejected')) process.exitCode = 1;
  else log('all passed');
} finally {
  await Promise.all(nodes.map(down));
  if (process.exitCode) console.error(`state and logs are kept in ${root}`);
  else rmSync(root, { recursive: true, force: true });
}
