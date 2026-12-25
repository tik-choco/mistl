// One isolated daemon, offline, with throwaway keys: protects the root key with
// a passphrase file and, where it works, with the key store of this system.
// secret-service and keychain leave an unused entry in the real key store.
// `watched` protects it around an update that crashes, which takes 75 s.
// --old and --refuses take published releases: --old must refuse the protected
// identity, --refuses (repeatable) must report the state format.
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { chmodSync, copyFileSync, cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { parseArgs, promisify } from 'node:util';
import { Node, freePort, need, sleep } from './relay-lab.mjs';

const { values } = parseArgs({ options: {
  bin: { type: 'string', default: 'target/debug/mistl' }, old: { type: 'string' },
  method: { type: 'string', multiple: true, default: ['passphrase', 'auto', 'watched'] },
  refuses: { type: 'string', multiple: true, default: [] },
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

/** Every file under `dir` that contains `secret`. */
const filesWith = (dir, secret) => readdirSync(dir, { recursive: true, withFileTypes: true }).filter(f => f.isFile())
  .map(f => path.join(f.parentPath, f.name)).filter(f => readFileSync(f).includes(secret));

async function watched() {
  const root = mkdtempSync(path.join(tmpdir(), 'mistl-protect-watch-'));
  const passFile = path.join(root, 'pass.txt');
  writeFileSync(passFile, `${randomBytes(12).toString('hex')}\n`, { mode: 0o600 });
  const options = { nostr: false, env: { MISTL_IDENTITY_PASSPHRASE_FILE: passFile } };
  const node = new Node(bin, root, 'own', await freePort(), undefined, undefined, options);
  const protect = () => node.cli('key', 'protect', '--method', 'passphrase', '--yes');
  let supervisor;
  try {
    await node.prepare();
    await node.start();
    const did = node.did;
    const channel = ['dev', 'beta', 'stable'].find(c => existsSync(path.join(root, c, 'own/data/identity')));
    const data = path.join(root, channel, 'own/data');
    const secret = JSON.parse(readFileSync(path.join(data, 'identity/identity.json'))).private_key_pkcs8;
    const format = () => JSON.parse(readFileSync(path.join(data, 'state-format.json'))).format;
    await node.stop();

    // The "new version" is this build too, started by the copy of the old one.
    const exe = path.join(root, 'bin/mistl'), kept = path.join(data, 'update-backup/mistl');
    for (const file of [exe, kept]) {
      mkdirSync(path.dirname(file), { recursive: true });
      copyFileSync(bin, file);
      chmodSync(file, 0o755);
    }
    supervisor = execFile(kept, node.args('daemon', 'update-watch', '--release', '99.0.0', '--exe', exe),
      { env: { ...process.env, HOME: root, ...options.env } });
    const ended = new Promise(r => supervisor.once('exit', r));
    const running = () => need('daemon', async () => (await node.json('daemon', 'status')).pid, 30000);
    const first = await running();
    assert.equal(filesWith(path.join(data, 'update-backup/state'), secret).length, 0, 'no key in the snapshot');
    await assert.rejects(protect(), /may still go back/);
    assert.equal(filesWith(data, secret).length, 2);
    assert.equal(format(), 1);

    // As snapshots of earlier releases have it.
    const generation = readdirSync(path.join(data, 'update-backup/state')).find(name => name.startsWith('files-'));
    const saved = path.join(data, 'update-backup/state', generation, 'data/identity');
    cpSync(path.join(data, 'identity'), saved, { recursive: true });
    process.kill(first, 'SIGABRT');
    await ended;
    const started = Date.now();
    assert.notEqual(await running(), first);
    assert.equal((await node.json('key', 'list'))[0].did, did);
    assert.equal(JSON.parse(readFileSync(path.join(data, 'update-state.json'))).rejected.version, '99.0.0');
    console.log('ok  watched: no protection during the watch, the crash is undone with the same DID');

    await assert.rejects(protect(), /may still go back/);
    await sleep(started + 71000 - Date.now());
    assert.match(await protect(), /protected \(passphrase\)/);
    assert.deepEqual(filesWith(data, secret), []);
    assert.equal(format(), 2);
    await node.cli('daemon', 'stop');
    const { stdout } = await run(bin, node.args('daemon', 'state-check'));
    assert.equal(JSON.parse(stdout).ok, true);
    console.log('ok  watched: protected afterwards, no plain key in the data directory, format 2');

    for (const old of values.refuses) {
      // Published releases use the stable directory and their own owner mark.
      const copy = path.join(root, path.basename(old));
      cpSync(path.join(root, channel, 'own'), path.join(copy, 'stable/own'), { recursive: true });
      rmSync(path.join(copy, 'stable/own/data/instance.json'), { force: true });
      const check = () => run(path.resolve(old), ['--state-dir', copy, '--instance', 'own', '--no-tray', 'daemon', 'state-check'],
        { env: { ...process.env, HOME: root } });
      const error = await check().then(() => null, e => e);
      assert.equal(error?.code, 3, `${old} accepts the protected key`);
      assert.match(error.stdout, /state format 2/);
      writeFileSync(path.join(copy, 'stable/own/data/state-format.json'), '{"format":1,"written_by":"test"}');
      assert.equal(JSON.parse((await check()).stdout).ok, true);
      console.log(`ok  ${path.basename(old)} refuses format 2 and accepts format 1`);
    }

    // Restoring that snapshot brings neither the key nor the old format back.
    const manifest = path.join(data, 'update-backup/state/manifest.json');
    assert(existsSync(manifest));
    await node.cli('update', 'restore-state');
    assert.deepEqual(filesWith(data, secret), []);
    assert.equal(format(), 2);
    await node.start();
    assert.equal(node.did, did);
    await node.cli('key', 'unprotect', '--yes');
    assert.equal(format(), 1);
    console.log('ok  watched: restore-state keeps the protection, unprotect allows earlier releases again');
  } finally {
    supervisor?.kill();
    await node.cli('daemon', 'stop').catch(() => {});
    await node.stop();
    rmSync(root, { recursive: true, force: true });
  }
}

await run(bin, ['--version']);
const results = await Promise.allSettled(values.method.map(method => method === 'watched' ? watched() : trial(method)));
for (const { reason } of results) if (reason) console.error(reason);
process.exitCode = results.some(r => r.status === 'rejected') ? 1 : 0;
