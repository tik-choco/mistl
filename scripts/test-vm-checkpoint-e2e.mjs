// Interrupts checkpoints and restores of real VMs (daemon killed, writes failing,
// disk full), on one host and in an HA group, and checks that the temporary data
// is reclaimed while complete checkpoints stay intact and restorable.
// Only made-up data: the base image is blank and the overlay gets a marker plus
// random bytes. Only a temporary directory is writable. One host runs without any
// network. The HA group is two hosts and a witness, whose relay is the embedded one
// of a fourth daemon. WebRTC does not connect over 127.0.0.1, so they use an
// address of this machine; link-shim.c refuses every other one.
// Linux x86_64, needs bwrap, cc, ss, prlimit, qemu (with qemu-img and qemu-io) and ssh.
//   node scripts/test-vm-checkpoint-e2e.mjs [--bin PATH] [--only local|ha] [--out FILE]
// Results: docs/vm-checkpoint-cleanup-2026-12-19.ja.md
import assert from 'node:assert/strict';
import { execFile, execFileSync, spawn, spawnSync } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import { copyFileSync, cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, renameSync, rmSync, statfsSync, symlinkSync, writeFileSync } from 'node:fs';
import { networkInterfaces, tmpdir } from 'node:os';
import path from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { parseArgs, promisify } from 'node:util';
import { Node, freePort, need, outside, tcpOpen } from './relay-lab.mjs';

const { values: opt } = parseArgs({ options: { bin: { type: 'string', default: 'target/debug/mistl' }, only: { type: 'string', default: 'local,ha' }, out: { type: 'string' } } });
const MIB = 1 << 20;

if (!process.env.LAB_ROOT) {
  const script = realpathSync(fileURLToPath(import.meta.url));
  const node = realpathSync(process.execPath);
  const bin = realpathSync(opt.bin);
  // Independent of each other, so they run side by side.
  const reports = await Promise.all(opt.only.split(',').map(async (suite) => {
    const root = realpathSync(mkdtempSync(path.join(tmpdir(), 'mistl-vm-ckpt-')));
    for (const dir of ['home', 'tmp', 'small']) mkdirSync(path.join(root, dir));
    if (suite === 'ha') execFileSync('cc', ['-shared', '-fPIC', '-O2', '-o', path.join(root, 'link-shim.so'), path.join(path.dirname(script), 'link-shim.c'), '-ldl']);
    const child = spawn('bwrap', ['--unshare-user', '--uid', '0', '--gid', '0', '--unshare-pid', ...(suite === 'ha' ? [] : ['--unshare-net']), '--unshare-ipc',
      '--die-with-parent', '--cap-drop', 'ALL', '--ro-bind', '/', '/', '--proc', '/proc', '--dev', '/dev',
      '--tmpfs', '/run', '--tmpfs', '/tmp', '--tmpfs', '/etc/ssh',
      ...[path.dirname(script), node, bin].flatMap((file) => ['--ro-bind', file, file]),
      '--bind', root, root, '--size', String(40 * MIB), '--tmpfs', path.join(root, 'small'), '--chdir', root,
      node, script, '--bin', bin, '--only', suite],
    { stdio: 'inherit', env: { PATH: process.env.PATH, HOME: path.join(root, 'home'), TMPDIR: path.join(root, 'tmp'), LAB_ROOT: root } });
    const error = await new Promise((done) => child.once('error', (e) => done(`cannot run bwrap: ${e.message}`)).once('exit', () => done(null)));
    const written = path.join(root, 'report.json');
    const report = existsSync(written) ? JSON.parse(readFileSync(written)) : { error: error ?? 'no report' };
    if (!report.ok && !existsSync(written)) console.error(`${suite}: ${report.error}`);
    rmSync(root, { recursive: true, force: true });
    return [suite, report];
  }));
  if (opt.out) writeFileSync(opt.out, `${JSON.stringify(Object.fromEntries(reports), null, 2)}\n`);
  process.exit(reports.every(([, report]) => report.ok) ? 0 : 1);
}

const root = process.env.LAB_ROOT;
const MARKER = 'MISTL-DUMMY-PLAINTEXT';
const report = { steps: [], problems: [] };
const run = promisify(execFile);
const sha = (data) => createHash('sha256').update(data).digest('hex');
async function until(what, check, seconds, every = 100) {
  const end = Date.now() + seconds * 1000;
  for (;;) {
    const value = await check();
    if (value) return value;
    if (Date.now() > end) throw new Error(`timed out: ${what}`);
    await sleep(every);
  }
}
const step = (name, detail = {}) => {
  report.steps.push({ name, ...detail });
  console.log(JSON.stringify(report.steps.at(-1)));
};
const problem = (text) => { report.problems.push(text); console.log(`PROBLEM ${text}`); };
const isChunk = (file) => /\/[0-9a-f]{64}$/.test(file);
const isPending = (file) => file.endsWith('.pending');

// SIGXFSZ stays ignored in the daemons, so that a file size limit fails their writes instead of killing them.
const bin = path.join(root, 'mistl');
copyFileSync(opt.bin, `${bin}.bin`);
writeFileSync(bin, `#!/bin/sh\ntrap "" XFSZ\nexec "${bin}.bin" "$@"\n`, { mode: 0o755 });
const base = path.join(root, 'base.img');
await run('qemu-img', ['create', '-f', 'qcow2', base, '1G']);
const image = sha(readFileSync(base));

class Host extends Node {
  vm(...args) { return this.exec(400_000, ['vm', ...args]); }
  async vmJson(...args) { return JSON.parse(await this.vm(...args, '--json')); }
  async setup(room) {
    await this.prepare();
    await this.start();
    for (const [key, value] of Object.entries({ accel: 'tcg', network: 'isolated', image_sha256: image, ...(room ? { room } : {}) })) await this.cli('config', 'set', `vm.${key}`, value);
    await this.cli('vm', 'key');
    const key = readdirSync(this.root, { recursive: true, withFileTypes: true })
      .find((e) => e.name === 'id_ed25519' && e.parentPath.includes(`/${this.name}/`));
    this.vms = path.dirname(key.parentPath);
    mkdirSync(path.join(this.vms, 'images'), { recursive: true });
    copyFileSync(base, path.join(this.vms, 'images', `${image}.img`));
  }
  use(id) { this.id = id; this.dir = path.join(this.vms, id); }
  async create() {
    const created = await this.vmJson('create', '--name', 'ckpt', '--memory', '1024', '--no-start');
    this.use((created.vm ?? created).server_id);
  }
  status() { return this.vmJson('status', this.id); }
  ha() { return this.vmJson('ha', 'status', this.id); }
  async qemu() { return (await this.status()).pid; }
  async kill() { await this.stop('SIGKILL'); }
  get chunks() { return path.join(this.dir, 'ckpt/chunks'); }
  /** All files of the checkpoint store and a partly restored disk. */
  names() {
    const list = (at) => { try { return readdirSync(path.join(this.dir, at), { withFileTypes: true }); } catch { return []; } };
    return ['ckpt', ...list('ckpt/chunks').map((shard) => `ckpt/chunks/${shard.name}`)]
      .flatMap((at) => list(at).filter((e) => e.isFile()).map((e) => `${at}/${e.name}`))
      .concat(existsSync(path.join(this.dir, 'disk.qcow2.restore')) ? ['disk.qcow2.restore'] : []).sort();
  }
  read(file) { return readFileSync(path.join(this.dir, file)); }
  contents() { return Object.fromEntries(this.names().map((name) => [name, sha(this.read(name))])); }
  fresh(good) { return this.names().filter((file) => isChunk(file) && !(file in good)).length; }

  /** Fills the stopped guest's disk with `mib` of made-up data. */
  async fill(mib) {
    const data = randomBytes(mib * MIB);
    for (let at = 0; at < data.length; at += 4096) data.write(MARKER, at);
    const file = path.join(root, `fake-${this.name}`);
    writeFileSync(file, data);
    await run('qemu-io', ['-f', 'qcow2', '-c', `write -s ${file} 0 ${mib}M`, path.join(this.dir, 'disk.qcow2')]);
    return { mib, hash: sha(data) };
  }
  async assertDisk({ mib, hash }, what) {
    const raw = path.join(root, `raw-${this.name}`);
    await run('qemu-img', ['dd', '-U', '-f', 'qcow2', '-O', 'raw', 'bs=1M', `count=${mib}`, `if=${path.join(this.dir, 'disk.qcow2')}`, `of=${raw}`]);
    assert(sha(readFileSync(raw)) === hash, `${what}: the disk holds other data`);
  }

  /** Compares the store with the state after the last good checkpoint. */
  check(name, good, detail) {
    const now = this.contents();
    const extra = Object.keys(now).filter((file) => !(file in good));
    const plain = (file) => isPending(file) || file === 'disk.qcow2.restore';
    const result = { plaintext_left: extra.filter(plain).length, other_files_left: extra.filter((file) => !plain(file)).length,
      good_files_damaged: Object.keys(good).filter((file) => now[file] !== good[file]).length };
    step(name, { ...detail, ...result });
    for (const [key, count] of Object.entries(result)) if (count) problem(`${name}: ${key} = ${count}`);
    // Do not let what a failing build left distort the next case.
    for (const file of extra) rmSync(path.join(this.dir, file));
  }

  /** Kills the daemon once `reached` holds while `command` runs, and starts it again. */
  async killed(name, good, reached, { command = 'checkpoint', keep = false, plaintext = isPending } = {}) {
    const qemu = await this.qemu();
    const result = this.vm(command, this.id).then(() => 'succeeded', () => 'failed');
    await until(`${name}: the moment to kill`, () => reached(this.names()), 60, 1);
    await this.kill();
    assert.equal(await result, 'failed');
    if (qemu && !keep) await until('QEMU exit', () => !existsSync(`/proc/${qemu}`), 30);
    const left = this.names().filter(plaintext);
    assert(left.length, 'the kill came too late');
    assert(left.some((file) => this.read(file).includes(MARKER)), 'the temporary data is not plaintext');
    const encrypted = this.fresh(good);
    await this.start();
    await this.status();
    await until('cleanup', () => this.names().every((file) => file in good), 15).catch(() => {});
    if (keep) {
      const vm = await until('the guest to be taken over', async () => { const vm = await this.status(); return vm.state === 'running' && vm; }, 60);
      assert.equal(vm.pid, qemu, 'the guest did not survive');
    }
    this.check(name, good, { plaintext_after_kill: left.length, encrypted_after_kill: encrypted });
  }
  async fails(name, good, pattern, measure = () => ({})) {
    const error = await this.vm('checkpoint', this.id).then(() => null, (e) => e.stderr.trim());
    assert(error, `${name}: the checkpoint succeeded`);
    assert.match(error, pattern);
    this.check(name, good, { error: error.split('\n')[0], ...measure() });
  }
  async limited(work) {
    // A staged chunk just fits this limit, its encrypted form is 16 bytes longer.
    const limit = (bytes) => run('prlimit', ['--pid', String(this.child.pid), `--fsize=${bytes}:`]);
    await limit(MIB);
    await work();
    await limit('unlimited');
  }
  /** Runs `work` with the chunks on a file system of 40 MiB. */
  async small(work) {
    const small = path.join(root, 'small', this.name);
    const kept = path.join(root, `chunks-${this.name}`);
    cpSync(this.chunks, small, { recursive: true });
    renameSync(this.chunks, kept);
    symlinkSync(small, this.chunks);
    const free = () => { const fs = statfsSync(small); return Number((fs.bavail * fs.bsize / MIB).toFixed(2)); };
    const before = free();
    await work(free, () => {
      if (free() < before - 1) problem(`${this.name}, disk full: ${(before - free()).toFixed(1)} MiB were not freed`);
      return { free_mib_before: before, free_mib_after: free() };
    });
    rmSync(this.chunks);
    renameSync(kept, this.chunks);
    rmSync(small, { recursive: true });
  }
}
const nodes = [];
const own = Object.values(networkInterfaces()).flat().map((a) => a.address);
const env = existsSync(path.join(root, 'link-shim.so')) ? { LD_PRELOAD: path.join(root, 'link-shim.so'), LINK_ALLOW: `,${own.join(',')},` } : {};
const open = (name, relayPort, room) => { const host = new Host(bin, path.join(root, 'state'), name, relayPort, room, room && `${room}-chat`, { env }); nodes.push(host); return host; };
/** Encrypted chunks appear next to the staged ones once a checkpoint is being committed. */
const committing = (good) => (list) => list.filter((file) => isChunk(file) && !(file in good)).length > 4;

async function local(relayPort) {
  const host = open('solo', relayPort, 'unused');
  await host.setup();
  await host.create();
  const first = await host.fill(8);
  await host.vm('checkpoint', host.id);
  let good = host.contents();
  host.check('local: good checkpoint', good);
  const second = await host.fill(192);
  await host.killed('local: killed while staging, VM stopped', good, (list) => list.filter(isPending).length > 4);
  await host.killed('local: killed while encrypting, VM stopped', good, committing(good));
  await host.limited(() => host.fails('local: encrypted write fails, VM stopped', good, /too large/i));
  await host.small((_, freed) => host.fails('local: disk full while staging, VM stopped', good, /no space left/i, freed));

  await host.vm('start', host.id);
  await host.limited(() => host.fails('local: encrypted write fails, VM running', good, /too large/i));
  assert.equal((await host.status()).state, 'running');
  await host.killed('local: killed while encrypting, VM running', good, committing(good));
  assert.equal((await host.status()).state, 'stopped');

  // Without waiting for anything after the start, so that it meets the cleanup.
  await host.stop();
  await host.start();
  await host.vm('checkpoint', host.id);
  good = host.contents();
  assert(Object.keys(good).every((file) => !isPending(file)));
  await host.vm('restore', host.id, '--seq', '1');
  await host.assertDisk(first, 'checkpoint 1');
  await host.killed('local: killed while restoring', good, (list) => list.some((file) => file === 'disk.qcow2.restore' && host.read(file).includes(MARKER)),
    { command: 'restore', plaintext: (file) => file === 'disk.qcow2.restore' });
  await host.assertDisk(first, 'after the killed restore');
  await host.vm('restore', host.id, '--seq', '2');
  await host.assertDisk(second, 'checkpoint 2');
  step('local: next checkpoint works, both restore to the original data');

  const third = await host.fill(96);
  await host.cli('config', 'set', 'vm.keep_on_restart', 'true');
  await host.vm('start', host.id);
  await host.killed('local: killed while encrypting, guest kept', good, committing(good), { keep: true });
  await host.vm('checkpoint', host.id);
  await host.vm('stop', '--force', host.id);
  await host.vm('restore', host.id, '--seq', '2');
  await host.vm('restore', host.id, '--seq', '3');
  await host.assertDisk(third, 'checkpoint 3');
  step('local: the kept guest survives and its next checkpoint restores');
}

async function ha(relayPort) {
  const [a, b, c] = ['a', 'b', 'c'].map((name) => open(name, relayPort, 'lab'));
  await Promise.all([a, b, c].map((host) => host.setup('lab-vm')));
  const ids = await Promise.all([a, b, c].map(async (host) => (await host.call('tunnel.status')).self_id));
  await a.create();
  const first = await a.fill(8);
  const { token } = await a.vmJson('ha', 'enable', a.id, '--peer', ids[1], '--witness', ids[2], '--interval', '0');
  for (const host of [b, c]) { host.use(a.id); await host.vm('ha', 'join', token); }
  const lease = (host) => until(`the lease of ${host.name}`, async () => (await host.ha()).lease_valid, 180, 500);
  const received = (host, seq) => until(`checkpoint ${seq} on ${host.name}`, async () => {
    const [h, o] = await Promise.all([host.ha(), host === a ? b.ha() : a.ha()]);
    return h.have_seq === seq && h.committed_seq === seq && o.committed_seq === seq;
  }, 300, 500);
  const capture = async (host) => (await host.vmJson('checkpoint', host.id)).seq;
  const same = () => {
    const [x, y] = [a, b].map((host) => host.names().filter(isChunk));
    assert.deepEqual(x, y, 'the hosts hold different chunks');
    assert(x.every((file) => a.read(file).equals(b.read(file))));
  };
  // Only manifests and complete chunks may remain; the contents are checked by restoring them.
  const settled = async (host, name, detail) => {
    const complete = (file) => isChunk(file) || file.endsWith('.manifest');
    await until(`${host.name} to settle`, () => host.names().every(complete), 30).catch(() => {});
    host.check(name, Object.fromEntries(Object.entries(host.contents()).filter(([file]) => complete(file))), detail);
  };
  await lease(a);
  let seq = await capture(a);
  await received(b, seq);
  same();
  let good = a.contents();
  let copy = b.contents();
  a.check('HA holder: good checkpoint', good);
  b.check('HA standby: good checkpoint received', copy);

  const second = await a.fill(40);
  await a.killed('HA holder: killed while encrypting', good, committing(good));
  await lease(a);
  assert.equal((await a.ha()).holder, ids[0], 'the restarted holder lost its role');
  await a.limited(() => a.fails('HA holder: encrypted write fails', good, /too large/i));
  await a.small((_, freed) => a.fails('HA holder: disk full while staging', good, /no space left/i, freed));
  assert.equal((await b.ha()).have_seq, seq);
  b.check('HA standby: untouched by the failures of the holder', copy);

  // The standby retries with every offer, so look at it right after it ran out of space.
  await b.small(async (free, freed) => {
    seq = await capture(a);
    await until('the full disk of the standby', () => free() < 1, 180, 1);
    await until('the standby to free it', () => b.fresh(copy) === 0, 30, 1);
    // No new transfer while looking.
    b.child.kill('SIGSTOP');
    b.check('HA standby: disk full while receiving', copy, freed());
    b.child.kill('SIGCONT');
    // Let it fail once more or wait, but not write while the chunks move back.
    await b.kill();
  });
  for (const file of b.names()) if (!(file in copy)) rmSync(path.join(b.dir, file));
  await b.start();
  await until('a running transfer', () => b.fresh(copy) > 4, 180, 1);
  await b.kill();
  const partial = b.fresh(copy);
  assert(partial > 4);
  b.child = null;
  await b.start();
  await received(b, seq);
  same();
  assert(Object.keys(copy).every((file) => sha(b.read(file)) === copy[file]));
  await settled(b, 'HA standby: killed while receiving, then completed', { encrypted_after_kill: partial });

  await a.vm('start', a.id);
  seq = await capture(a);
  await received(b, seq);
  const qemu = await a.qemu();
  copy = b.contents();
  await a.kill();
  await until('QEMU exit', () => !existsSync(`/proc/${qemu}`), 30);
  const restoring = () => { try { return b.read('disk.qcow2.restore').includes(MARKER); } catch { return false; } };
  await until('the restore after the failover', restoring, 240, 1);
  await b.kill();
  assert(restoring(), 'the kill came too late');
  await b.start();
  const runs = (host) => until(`the guest on ${host.name}`, async () => (await host.status()).state === 'running', 240, 500);
  await runs(b);
  await b.assertDisk(second, 'after the failover');
  b.check('HA failover: killed while restoring, then completed', copy);

  // The former holder comes back with its own files and gets the next checkpoint.
  await a.start();
  // Until it hears of the new epoch it still calls itself the holder, but has no lease.
  await until('the former holder to step down', async () => {
    const s = await a.ha();
    assert(!s.lease_valid || s.holder === ids[1], 'the former holder got a lease');
    return s.state === 'standby';
  }, 120, 200);
  await lease(b);
  seq = await capture(b);
  await received(a, seq);
  assert(!(await a.qemu()));
  await settled(a, 'HA former holder: rejoined and received');
  await b.vm('move', b.id, '--to', ids[0]);
  await runs(a);
  await a.assertDisk(second, 'after the move');
  await settled(a, 'HA new holder: planned move back');
  await settled(b, 'HA former holder: planned move back');
}

const external = new Set();
const sampler = setInterval(() => outside(nodes, external).catch(() => {}), 1000);
try {
  const relayPort = await freePort();
  const relay = open('relay', relayPort);
  await relay.prepare();
  await relay.start();
  await need('the relay', () => tcpOpen(relayPort));
  await { local, ha }[opt.only](relayPort);
  if (external.size) problem(`connections to other machines: ${[...external].join(', ')}`);
  report.ok = !report.problems.length;
} catch (error) {
  report.error = error.stack;
  console.error(error);
  for (const node of nodes) console.error(spawnSync('sh', ['-c', `echo "== ${node.name}"; grep -iE "vm|error" ${node.root}/${node.name}.log | tail -n 15`], { encoding: 'utf8' }).stdout);
} finally {
  clearInterval(sampler);
  if (!report.ok) process.exitCode = 1;
  // The namespace ends with this process and takes everything left along.
  for (const node of nodes) node.child?.kill('SIGKILL');
  writeFileSync(path.join(root, 'report.json'), `${JSON.stringify(report, null, 2)}\n`);
}
