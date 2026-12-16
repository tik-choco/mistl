// Live self-update check against the published GitHub release, in an isolated
// home and state directory: no installed mistl, autostart entry or running
// daemon is touched. Linux/macOS. Needs network access and a stable-channel
// build of this checkout stamped with a version older than TARGET:
//   MISTL_BUILD_CHANNEL=stable cargo build --profile lab   (version edited)
//   node scripts/test-update-e2e.mjs <old-binary> <target-version> [--vm]
// --vm also boots a real QEMU guest (downloads its base image) and waits for
// the automatic update to hold back until the guest is stopped.
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';

const [old, target] = process.argv.slice(2);
const withVm = process.argv.includes('--vm');
assert(old && target, 'usage: test-update-e2e.mjs <old-binary> <target-version> [--vm]');
const root = mkdtempSync(path.join(tmpdir(), 'mistl-update-e2e-'));
const env = { PATH: process.env.PATH, HOME: path.join(root, 'home'), TMPDIR: root, RUST_LOG: 'mistl=info' };
mkdirSync(env.HOME);
const sleep = ms => new Promise(r => setTimeout(r, ms));
const t0 = Date.now();
const log = msg => console.log(`[${((Date.now() - t0) / 1000).toFixed(1)}s] ${msg}`);
const sha = file => createHash('sha256').update(readFileSync(file)).digest('hex');
const alive = pid => { try { process.kill(pid, 0); return true; } catch { return false; } };
const oldSha = sha(old);
const pids = new Set();

async function waitFor(what, fn, ms, every = 500) {
  const deadline = Date.now() + ms;
  let last;
  while (Date.now() < deadline) {
    try { const v = await fn(); if (v) return v; } catch (e) { last = e; }
    await sleep(every);
  }
  throw new Error(`timed out waiting for ${what}${last ? `: ${last.message}` : ''}`);
}

// One isolated daemon with its own copy of the old binary.
class Box {
  constructor(name) {
    this.name = name;
    this.dir = path.join(root, name);
    this.bin = path.join(this.dir, 'bin', 'mistl');
    mkdirSync(path.dirname(this.bin), { recursive: true });
    copyFileSync(old, this.bin);
    chmodSync(this.bin, 0o755);
    this.args = ['--state-dir', path.join(this.dir, 'state'), '--instance', name, '--no-tray'];
  }
  // An explicit binary shows how the other version's CLI gets along.
  raw(args, timeout = 60000, bin = this.bin) {
    return spawnSync(bin, [...this.args, ...args], { env, encoding: 'utf8', timeout });
  }
  cli(args, timeout, bin) {
    const r = this.raw(args, timeout, bin);
    if (r.status !== 0) throw new Error(r.stderr || String(r.error));
    return JSON.parse(r.stdout.slice(0, r.stdout.lastIndexOf('}') + 1));
  }
  status() {
    const s = this.cli(['daemon', 'status'], 10000);
    pids.add(s.pid);
    return s;
  }
  update() { return this.cli(['update', 'status'], 15000); }
  async start(shell) {
    const run = [this.bin, ...this.args, 'daemon', 'run'];
    const child = shell
      ? spawn('sh', ['-c', `${shell}; exec "$@"`, 'sh', ...run], { env, stdio: 'ignore' })
      : spawn(run[0], run.slice(1), { env, stdio: 'ignore' });
    pids.add(child.pid);
    await waitFor(`${this.name} daemon`, () => this.status(), 20000);
    // Isolated instances start offline; turning that on restarts them once.
    if (!this.online) this.cli(['network', 'on'], 60000);
    this.online = true;
    return waitFor(`${this.name} to be online`, () => {
      const s = this.status();
      return s.network.state === 'on' && s;
    }, 30000);
  }
  // Off by default outside the installed instance.
  enableAuto() {
    for (const key of ['auto_apply', 'auto_restart', 'auto_check']) {
      const r = this.raw(['config', 'set', `update.${key}`, 'true']);
      assert.equal(r.status, 0, r.stderr);
    }
  }
  async stop() {
    const { pid } = this.status();
    this.raw(['daemon', 'stop']);
    await waitFor(`${this.name} to stop`, () => !alive(pid), 45000);
  }
  find(name) {
    const walk = dir => readdirSync(dir, { withFileTypes: true }).flatMap(e =>
      e.isDirectory() ? walk(path.join(dir, e.name)) : [path.join(dir, e.name)]);
    return walk(this.dir).filter(f => path.basename(f).startsWith(name));
  }
  log() { return this.find('daemon.log').map(f => readFileSync(f, 'utf8')).join('\n'); }
  leftovers() { return this.find('.mistl-update-'); }
}

async function explicitUpdate() {
  const box = new Box('explicit');
  const before = await box.start();
  box.cli(['update', 'install', target], 180000);
  assert.notEqual(sha(box.bin), oldSha);
  assert.equal(box.update().staged, target);
  // New CLI with the old daemon, then the old CLI with the new daemon.
  assert.equal(box.status().version, before.version);
  box.cli(['status'], 20000);
  box.raw(['daemon', 'restart']);
  const after = await waitFor('the new version', () => {
    const s = box.status();
    return s.version === target && s;
  }, 60000);
  assert.notEqual(after.pid, before.pid);
  assert.equal(box.cli(['daemon', 'status'], 10000, old).version, target);
  const [backup] = box.find('mistl').filter(f => f.includes('update-backup'));
  assert.equal(sha(backup), oldSha, 'the replaced version is kept');
  assert.deepEqual(box.leftovers(), []);
  await box.stop();
  // Downgrade by hand: the kept copy opens the state the new version used.
  copyFileSync(backup, box.bin);
  assert.equal((await box.start()).version, before.version);
  await box.stop();
  log(`explicit update ${before.version} -> ${target} and back: ok`);
}

async function brokenVersion() {
  const box = new Box('broken');
  const before = await box.start();
  box.cli(['update', 'install', target], 180000);
  // Passes `--version`, crashes as a daemon.
  rmSync(box.bin);
  writeFileSync(box.bin, `#!/bin/sh\n[ "$1" = --version ] && echo 'mistl ${target} stable' && exit 0\nkill -SEGV $$\n`, { mode: 0o755 });
  box.raw(['daemon', 'restart', '--no-wait'], 60000, old);
  const after = await waitFor('the old version to return', () => {
    const s = box.cli(['daemon', 'status'], 10000, old);
    pids.add(s.pid);
    return s.pid !== before.pid && s;
  }, 60000);
  assert.equal(after.version, before.version);
  assert.equal(sha(box.bin), oldSha, 'the old executable is back');
  assert.equal(box.update().rejected.version, target);
  box.enableAuto();
  const skipped = await waitFor('the automatic check to skip it', () => {
    const { last_result: r } = box.update();
    return r?.includes('skipped') && r;
  }, 60000);
  log(`crashing new version: old one restored; ${skipped}`);
  await box.stop();

  // The executable's directory cannot be written any more either.
  const locked = new Box('locked');
  const first = await locked.start();
  locked.cli(['update', 'install', target], 180000);
  rmSync(locked.bin);
  writeFileSync(locked.bin, '#!/bin/sh\nexit 1\n', { mode: 0o755 });
  chmodSync(path.dirname(locked.bin), 0o555);
  try {
    locked.raw(['daemon', 'restart', '--no-wait'], 60000, old);
    const back = await waitFor('the old version from its backup', () => {
      const s = locked.cli(['daemon', 'status'], 10000, old);
      pids.add(s.pid);
      return s.pid !== first.pid && s;
    }, 60000);
    assert.equal(back.version, first.version);
    locked.raw(['daemon', 'stop'], 20000, old);
    await waitFor('it to stop', () => !alive(back.pid), 45000);
  } finally {
    chmodSync(path.dirname(locked.bin), 0o755);
  }
  log('old version not restorable: started from its backup');
}

async function noRollback() {
  // The copy of the running version cannot be kept: an automatic update stops.
  const box = new Box('postponed');
  const before = await box.start();
  const data = path.dirname(box.find('daemon.log')[0]);
  writeFileSync(path.join(data, 'update-backup'), 'dummy');
  box.enableAuto();
  const postponed = await waitFor('the update to be postponed', () => {
    const { last_result: r } = box.update();
    return r?.includes('postponed') && r;
  }, 90000);
  assert.equal(sha(box.bin), oldSha);
  assert.equal(box.update().staged, null);
  assert.equal(box.update().rejected, null, 'the release is not to blame');
  assert.equal(box.status().pid, before.pid);
  assert.deepEqual(box.leftovers(), []);
  log(`no copy of the running version: ${postponed}`);
  await box.stop();

  // Staged with a good copy that is damaged afterwards and cannot be remade.
  const hurt = new Box('damaged');
  const first = await hurt.start();
  assert.equal(hurt.cli(['update', 'install', target], 180000).rollback_ready, true);
  const [backup] = hurt.find('mistl').filter(f => f.includes('update-backup'));
  writeFileSync(backup, '#!/bin/sh\nexit 1\n');
  chmodSync(path.dirname(backup), 0o555);
  try {
    hurt.enableAuto();
    const held = await waitFor('the automatic restart to be refused', () => {
      const { last_result: r } = hurt.update();
      return r?.includes('could not be secured') && r;
    }, 200000);
    assert.equal(hurt.status().pid, first.pid);
    log(`damaged copy: ${held}`);
    // Restarted by hand, the daemon stays on the version that works.
    hurt.raw(['daemon', 'restart', '--no-wait'], 60000, old);
    const back = await waitFor('the daemon to return', () => {
      const s = hurt.status();
      return s.pid !== first.pid && s;
    }, 60000);
    assert.equal(back.version, first.version);
    assert.equal(sha(hurt.bin), oldSha);
    log('damaged copy, restarted by hand: the old version is back in place');
    await hurt.stop();
  } finally {
    chmodSync(path.dirname(backup), 0o755);
  }
}

async function interrupted() {
  const box = new Box('interrupted');
  for (const delay of [100, 250, 400, 550, 700, 850, 1000, 2000]) {
    const { pid } = await box.start();
    const apply = spawn(box.bin, [...box.args, 'update', 'install', target], { env, stdio: 'ignore' });
    await sleep(delay);
    process.kill(pid, 'SIGKILL');
    await waitFor('the kill', () => !alive(pid), 10000);
    if (apply.exitCode === null) apply.kill();
    const version = spawnSync(box.bin, ['--version'], { env, encoding: 'utf8' }).stdout.split(' ')[1];
    log(`killed ${delay} ms into the update: the executable runs (${version}), ${box.leftovers().length} leftovers`);
    assert(version, 'an executable is always in place');
    copyFileSync(old, `${box.bin}.next`);
    spawnSync('mv', ['-f', `${box.bin}.next`, box.bin]);
  }
}

async function noSpace() {
  const box = new Box('nospace');
  // Files over 20 MiB cannot be written (EFBIG), as on a full disk.
  await box.start("trap '' XFSZ; ulimit -f 40960");
  const r = box.raw(['update', 'install', target], 180000);
  assert.notEqual(r.status, 0);
  assert.equal(sha(box.bin), oldSha);
  assert.deepEqual(box.leftovers(), []);
  assert.equal(box.update().rejected, null, 'may be retried');
  log(`write failure: ${r.stderr.trim().split('\n').pop()}`);
  await box.stop();
}

async function automatic() {
  const box = new Box('auto');
  const before = await box.start();
  let vm;
  if (withVm) {
    ({ vm } = box.cli(['vm', '--json', 'create', '--name', 'update-e2e', '--memory', '1024', '--cpus', '1', '--disk', '10'], 900000));
    log(`VM ${vm.server_id} is ${vm.state}`);
    box.enableAuto();
    const held = await waitFor('the update to wait for the VM', () => {
      const u = box.update();
      return u.last_result?.includes('restart waits for') && u;
    }, 300000);
    log(held.last_result);
    assert(held.restart_blocked_by.some(b => b.kind === 'vm'), JSON.stringify(held.restart_blocked_by));
    // The staged CLI may not know this field yet.
    assert(box.cli(['status'], 20000, old).update.restart_blocked_by.length);
    await sleep(150000);
    assert.equal(box.status().pid, before.pid, 'not restarted under the VM');
    assert.equal(box.cli(['vm', '--json', 'ls']).vms[0].state, 'running');
    // Unknown state: a damaged record of another VM.
    const other = path.join(path.dirname(box.find('vm.json')[0]), '..', '0123456789abcdef');
    mkdirSync(other);
    writeFileSync(path.join(other, 'qemu-process.json'), '{');
    box.cli(['vm', '--json', 'stop', vm.server_id, '--force'], 90000);
    await sleep(130000);
    const unknown = box.update().restart_blocked_by;
    log(`VM stopped, other record damaged: ${JSON.stringify(unknown)}`);
    assert(unknown.some(b => b.kind === 'vm' && b.detail.includes('unknown')));
    assert.equal(box.status().pid, before.pid, 'not restarted on an unknown VM state');
    rmSync(other, { recursive: true });
  } else {
    box.enableAuto();
  }
  const after = await waitFor('the automatic restart', () => {
    const s = box.status();
    return s.version === target && s;
  }, 300000, 2000);
  log(`automatic update ${before.version} -> ${after.version}`);
  await box.stop();
}

let failed = false;
try {
  const only = process.env.ONLY?.split(',');
  for (const test of [explicitUpdate, brokenVersion, noRollback, interrupted, noSpace, automatic]) {
    if (!only || only.includes(test.name)) await test();
  }
  log('all ok');
} catch (error) {
  failed = true;
  console.error(error);
} finally {
  // Only processes started from this run's own directory.
  for (const pid of pids) if (alive(pid)) { try { process.kill(pid, 'SIGTERM'); } catch { /* gone */ } }
  await sleep(2000);
  for (const pid of pids) if (alive(pid)) { try { process.kill(pid, 'SIGKILL'); } catch { /* gone */ } }
  if (failed || process.env.KEEP) console.log(`kept ${root}`);
  else if (existsSync(root)) rmSync(root, { recursive: true, force: true });
}
process.exit(failed ? 1 : 0);
