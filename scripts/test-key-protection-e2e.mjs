// One isolated daemon, offline, with throwaway keys: protects the root key with
// a passphrase file and, where it works, with the key store of this system.
// secret-service and keychain leave an unused entry in the real key store.
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { cpSync, existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { parseArgs, promisify } from 'node:util';
import { Node, freePort } from './relay-lab.mjs';

const { values } = parseArgs({ options: {
  bin: { type: 'string', default: 'target/debug/mistl' }, old: { type: 'string' },
  method: { type: 'string', multiple: true, default: ['passphrase', 'auto'] },
} });
const bin = path.resolve(values.bin);
assert(existsSync(bin), `build mistl first or use --bin (${bin})`);
const run = promisify(execFile);

async function trial(method) {
  const root = mkdtempSync(path.join(tmpdir(), 'mistl-protect-'));
  const passFile = path.join(root, 'pass.txt');
  writeFileSync(passFile, `${randomBytes(12).toString('hex')}\n`, { mode: 0o600 });
  const node = new Node(bin, root, 'own', await freePort(), undefined, undefined, { nostr: false,
    env: method === 'passphrase' ? { MISTL_IDENTITY_PASSPHRASE_FILE: passFile } : {} });
  const pass = ['--passphrase', randomBytes(12).toString('hex')];
  const exported = path.join(root, 'export.json');
  try {
    await node.prepare();
    await node.start();
    const did = node.did;
    const channel = ['dev', 'beta', 'stable'].find(c => existsSync(path.join(root, c, 'own/data/identity')));
    const dir = path.join(root, channel, 'own/data/identity');
    const secret = JSON.parse(readFileSync(path.join(dir, 'identity.json'))).private_key_pkcs8;
    const holders = () => readdirSync(dir, { recursive: true, withFileTypes: true }).filter(f => f.isFile())
      .map(f => path.join(f.parentPath, f.name)).filter(f => readFileSync(f, 'utf8').includes(secret));
    const shown = async () => (await node.call('key.protection'));
    assert.equal(holders().length, 2);
    await node.cli('key', 'export', '--out', exported, ...pass);

    assert.match(await node.cli('key', 'protect'), /not protected/);
    assert.equal(holders().length, 2, 'showing changes nothing');
    await assert.rejects(node.call('key.protect', { confirm: true }), /only through the local mistl CLI/);
    try {
      await node.cli('key', 'protect', '--method', method, '--yes');
    } catch (error) {
      if (method !== 'auto' || !/no key store/.test(error.stderr)) throw error;
      assert.equal(holders().length, 2);
      console.log('skip  no key store works here');
      return;
    }
    assert.deepEqual(holders(), []);
    const used = (await shown()).method;
    assert.equal((await shown()).protected, true);
    await node.stop(); await node.start();
    assert.equal(node.did, did);
    console.log(`ok  ${used}: no plain key left, same DID after a restart`);

    if (values.old) {
      await node.stop();
      const copy = path.join(root, 'old');
      // Published releases use the stable directory and refuse the instance of
      // another channel, so only identity/ moves.
      const old = new Node(path.resolve(values.old), copy, 'own', await freePort(), undefined, undefined, { nostr: false });
      await old.prepare();
      cpSync(dir, path.join(copy, 'stable/own/data/identity'), { recursive: true });
      try { await assert.rejects(old.start(), /key.did/); } finally { await old.stop(); }
      const after = JSON.parse(readFileSync(path.join(copy, 'stable/own/data/identity/meta.json')));
      assert.deepEqual(readFileSync(path.join(copy, 'stable/own/data/identity/key.pkcs8.b64')), readFileSync(path.join(dir, 'key.pkcs8.b64')));
      assert.equal(after.did, did, 'the old release made no new key');
      console.log('ok  the earlier release refuses instead of making a new key');
      await node.start();
    }

    // The key store is lost: damage what it returned the wrapping key from.
    await node.stop();
    const file = path.join(dir, 'identity.json');
    const record = JSON.parse(readFileSync(file));
    record.sealed_key.protector.id = '0'.repeat(32);
    record.sealed_key.protector.blob = 'AAAA';
    writeFileSync(file, JSON.stringify(record), { mode: 0o600 });
    await assert.rejects(node.start(), /No new key was created/);
    assert.equal((await shown()).did, did);
    await node.cli('key', 'import', exported, ...pass);
    await node.stop(); await node.start();
    assert.equal(node.did, did);
    assert.deepEqual(holders(), []);
    console.log(`ok  ${used}: a lost key store stops mistl, an export brings the DID back`);

    await node.cli('key', 'unprotect', '--yes');
    assert.equal(holders().length, 2);
    await node.stop(); await node.start();
    assert.equal(node.did, did);
    console.log(`ok  ${used}: back to plain files`);
  } finally {
    await node.stop();
    rmSync(root, { recursive: true, force: true });
  }
}

await run(bin, ['--version']);
const results = await Promise.allSettled(values.method.map(trial));
for (const { reason } of results) if (reason) console.error(reason);
process.exitCode = results.some(r => r.status === 'rejected') ? 1 : 0;
