// Restarts, replaces and kills the daemon under a working QEMU guest ([vm]
// keep_on_restart) and records what the guest and an open SSH session notice.
// It runs in namespaces of its own without network, and only a temporary
// directory is writable: the host's files are read-only, and its devices (but
// /dev/kvm), sockets in /run and /tmp, and environment are left out. The test
// refuses to start if anything else is writable.
// Linux x86_64, needs bwrap, qemu, ssh and the VM base image. TCG is enough
// (about 7 minutes).
//   node scripts/test-vm-keep-e2e.mjs --image noble-server-cloudimg-amd64.img
// Options: --bin PATH, --next PATH (a build of the same channel to switch to while the guest
// runs), --accel kvm|tcg (default auto), --off-only (only show what happens
// without the setting; works with older builds), --out FILE, KEEP=1
import assert from 'node:assert/strict';
import { execFile, spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { accessSync, constants, copyFileSync, createReadStream, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, readlinkSync, realpathSync, renameSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { connect } from 'node:net';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { parseArgs, promisify } from 'node:util';

const { values: opt } = parseArgs({ options: {
  image: { type: 'string' }, bin: { type: 'string', default: 'target/debug/mistl' }, next: { type: 'string' },
  accel: { type: 'string', default: 'auto' }, 'off-only': { type: 'boolean', default: false }, out: { type: 'string' },
} });
assert(opt.image, 'usage: test-vm-keep-e2e.mjs --image IMG [--bin PATH] [--next PATH] [--accel kvm|tcg] [--off-only] [--out FILE]');

if (!process.env.MISTL_E2E_ROOT) {
  const out = opt.out && path.resolve(opt.out);
  if (out) accessSync(path.dirname(out), constants.W_OK);
  const inputs = Object.fromEntries(['image', 'bin', 'next'].filter((name) => opt[name]).map((name) => [name, realpathSync(opt[name])]));
  const script = realpathSync(fileURLToPath(import.meta.url));
  const root = realpathSync(mkdtempSync(path.join(tmpdir(), 'mistl-vm-keep-')));
  for (const dir of ['home', 'tmp']) mkdirSync(path.join(root, dir));
  const r = spawnSync('bwrap', ['--unshare-user', '--uid', '0', '--gid', '0', '--unshare-pid', '--unshare-net', '--unshare-ipc',
    '--die-with-parent', '--cap-drop', 'ALL', '--ro-bind', '/', '/', '--proc', '/proc',
    // A read-only mount does not stop writes to a device or a connection to a socket.
    '--dev', '/dev', '--dev-bind-try', '/dev/kvm', '/dev/kvm', '--tmpfs', '/run', '--tmpfs', '/tmp',
    // ssh refuses the system's configuration, its owner being unknown here.
    '--tmpfs', '/etc/ssh',
    // The inputs may be in /tmp themselves.
    ...[script, realpathSync(process.execPath), ...Object.values(inputs)].flatMap((file) => ['--ro-bind', file, file]),
    '--bind', root, root, '--chdir', root, realpathSync(process.execPath), script,
    ...Object.entries(inputs).flatMap(([name, file]) => [`--${name}`, file]), '--accel', opt.accel, ...(opt['off-only'] ? ['--off-only'] : [])],
  { stdio: 'inherit', env: { PATH: process.env.PATH, HOME: path.join(root, 'home'), TMPDIR: path.join(root, 'tmp'), MISTL_E2E_ROOT: root } });
  if (r.error) console.error(`cannot run bwrap: ${r.error.message}`);
  const written = path.join(root, 'report.json');
  if (out && existsSync(written)) copyFileSync(written, out);
  if (process.env.KEEP) console.log(`kept ${root}`);
  else rmSync(root, { recursive: true, force: true });
  process.exit(r.status ?? 1);
}

const root = process.env.MISTL_E2E_ROOT;
{
  // Trust the mounts, not the variable: /proc/self/mountinfo has the mount point and its options in fields 5 and 6.
  // bwrap silently leaves mounts writable that this user cannot reach, such as Docker's; nothing in here can reach them either.
  const reachable = (at) => { try { statSync(at); return true; } catch (error) { return !['EACCES', 'ENOENT'].includes(error.code); } };
  const own = [root, '/proc', '/dev', '/run', '/tmp', '/etc/ssh'];
  const writable = readFileSync('/proc/self/mountinfo', 'utf8').trim().split('\n').map((line) => line.split(' '))
    .filter((fields) => fields[5].split(',').includes('rw'))
    .map((fields) => fields[4].replace(/\\(\d{3})/g, (_, octal) => String.fromCharCode(parseInt(octal, 8))))
    .filter((at) => !own.some((dir) => at === dir || at.startsWith(`${dir}/`)) && reachable(at));
  assert.deepEqual(writable, [], 'not isolated: the host is writable at these mount points');
}
const bin = path.join(root, 'mistl');
copyFileSync(opt.bin, bin);
const started = Date.now();
const report = { steps: [] };
const step = (name, detail = {}) => {
  const entry = { name, at_s: Math.round((Date.now() - started) / 1000), ...detail };
  report.steps.push(entry);
  console.log(JSON.stringify(entry));
};
const run = promisify(execFile);
const cli = async (...args) => (await run(bin, ['--state-dir', path.join(root, 'state'), '--instance', 'vm-keep', '--no-tray', ...args],
  { maxBuffer: 16 << 20, timeout: 400_000 })).stdout.trim();
const json = async (...args) => JSON.parse(await cli(...args, '--json'));
const sha = async (file) => {
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(file)) hash.update(chunk);
  return hash.digest('hex');
};
async function until(what, check, seconds, every = 500) {
  const end = Date.now() + seconds * 1000;
  for (let last; ; await sleep(every)) {
    try { const value = await check(); if (value) return value; } catch (error) { last = error; }
    if (Date.now() > end) throw new Error(`timed out: ${what}${last ? `: ${last.message}` : ''}`);
  }
}
const alive = (pid) => { try { return readFileSync(`/proc/${pid}/stat`, 'utf8').split(') ')[1][0] !== 'Z'; } catch { return false; } };
const pids = (test) => readdirSync('/proc').filter((p) => /^\d+$/.test(p) && alive(p)).filter((p) => {
  try { return test(readFileSync(`/proc/${p}/cmdline`, 'utf8').split('\0')); } catch { return false; }
}).map(Number);
const qemus = () => pids((args) => /qemu-system/.test(args[0]));
const daemon = () => pids((args) => args[0] === bin && args.includes('run') && args.includes('daemon'))[0];

let id;
const status = () => json('vm', 'status', id);
let sshArgs;
const ssh = async (command, timeout = 60_000) => (await run('ssh', [...sshArgs, command], { timeout, maxBuffer: 64 << 20 })).stdout.trim();

/** Waits for SSH, then starts a job in the guest that counts and hashes without a break. */
async function boot() {
  const at = Date.now();
  const vm = await status();
  const dir = vmDir();
  sshArgs = ['-p', String(vm.ssh_port), '-i', path.join(dir, '../ssh/id_ed25519'), '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10',
    '-o', 'StrictHostKeyChecking=no', '-o', 'UserKnownHostsFile=/dev/null', '-o', 'LogLevel=ERROR', '-o', 'ServerAliveInterval=30', 'mistl@127.0.0.1'];
  await until('guest SSH', () => ssh('true', 20_000).then(() => true), 900, 2000);
  await ssh(`cat > job.sh <<'JOB'
n=0; h=start
while :; do
  n=$((n+1)); h=$(echo "$h $n" | sha256sum | cut -c1-64); read up _ < /proc/uptime
  echo "$n $up $h" >> job.log
  sleep 0.2
done
JOB
rm -f job.log; nohup bash job.sh >/dev/null 2>&1 & echo`);
  const [bootId, uptime] = (await ssh('cat /proc/sys/kernel/random/boot_id; cut -d" " -f1 /proc/uptime')).split('\n');
  return { bootId, uptime: Number(uptime), ssh_after_s: Math.round((Date.now() - at) / 1000) };
}
const vmDir = () => {
  const find = (dir) => readdirSync(dir, { withFileTypes: true }).filter((e) => e.isDirectory())
    .flatMap((e) => e.name === id ? [path.join(dir, id)] : e.name === 'images' ? [] : find(path.join(dir, e.name)));
  return find(path.join(root, 'state'))[0];
};

/** One SSH session that stays open and prints a line every 0.2 s. */
function session() {
  const child = spawn('ssh', [...sshArgs, 'n=0; while read up _ < /proc/uptime; do n=$((n+1)); echo "$$ $n $up"; sleep 0.2; done'], { stdio: ['ignore', 'pipe', 'inherit'] });
  const lines = [];
  let rest = '';
  let ended = false;
  child.on('exit', () => { ended = true; });
  child.stdout.on('data', (data) => {
    const parts = (rest + data).split('\n');
    rest = parts.pop();
    for (const part of parts) lines.push([Date.now(), ...part.split(' ').map(Number)]);
  });
  return {
    ready: () => until('SSH session output', () => lines.length > 5, 60),
    ended: () => ended,
    /** Checks that nothing was lost and returns the longest silence. */
    async close(expectedGapS) {
      const count = lines.length;
      await until('output after the interruption', () => ended || lines.length > count + 5, 60);
      assert(!ended, 'the SSH session ended');
      child.kill();
      lines.forEach((line, i) => assert.equal(line[2], i + 1, 'lines were lost'));
      assert.equal(new Set(lines.map((line) => line[1])).size, 1);
      const gap = Math.max(...lines.slice(1).map((line, i) => line[0] - lines[i][0]));
      if (expectedGapS) assert(gap < expectedGapS * 1000, `the session was silent for ${gap} ms`);
      return { lines: lines.length, longest_gap_ms: gap };
    },
    kill: () => child.kill(),
  };
}

/** Verifies the guest's own log: every step present, time only moves forward, hashes chain. */
async function job(before) {
  const [bootId, ...rows] = (await ssh('cat /proc/sys/kernel/random/boot_id job.log')).split('\n');
  assert.equal(bootId, before.bootId, 'the guest rebooted');
  let hash = 'start';
  let last = 0;
  let gap = 0;
  rows.forEach((row, i) => {
    const [n, up, h] = row.split(' ');
    hash = createHash('sha256').update(`${hash} ${i + 1}\n`).digest('hex');
    assert.equal(Number(n), i + 1);
    assert.equal(h, hash);
    if (i) gap = Math.max(gap, Number(up) - last);
    assert(Number(up) >= last);
    last = Number(up);
  });
  return { job_steps: rows.length, job_longest_gap_s: Number(gap.toFixed(2)), guest_uptime_s: last };
}

const running = async (pid) => {
  const vm = await status();
  return vm.state === 'running' && (!pid || vm.pid === pid) && vm;
};
/** Runs `action` under a working guest and checks that only the daemon noticed. */
async function survives(name, guest, action, gapS = 10) {
  const [qemu] = qemus();
  const old = daemon();
  const open = session();
  await open.ready();
  const at = Date.now();
  const detail = await action(old);
  const vm = await until('the guest in `vm status`', () => running(qemu), 60);
  const regained = Date.now() - at;
  assert.notEqual(daemon(), old);
  assert.deepEqual(qemus(), [qemu]);
  assert.equal(vm.survives_restart, true);
  assert.equal(vm.last_error, null);
  step(name, { ...detail, control_regained_ms: regained, vm_uptime_s: vm.uptime_secs, session: await open.close(gapS), ...await job(guest) });
}
const crash = async (pid) => { process.kill(pid, 'SIGKILL'); await until('daemon exit', () => !alive(pid), 10, 50); };
const start = () => cli('daemon', 'start');

async function qmp(command) {
  process.chdir(vmDir()); // the socket's full path may be too long
  const socket = connect('qmp.sock');
  socket.setEncoding('utf8');
  let text = '';
  socket.on('data', (data) => { text += data; });
  await until('QMP greeting', () => text.includes('"QMP"'), 10, 20);
  for (const execute of ['qmp_capabilities', command]) {
    text = '';
    socket.write(`${JSON.stringify({ execute })}\n`);
    await until(`QMP ${execute}`, () => text.includes('"return"'), 30, 20);
  }
  socket.destroy();
  process.chdir('/');
}

try {
  const image = await sha(opt.image);
  report.image_sha256 = image;
  report.bin_sha256 = await sha(bin);
  report.qemu = spawnSync('qemu-system-x86_64', ['--version'], { encoding: 'utf8' }).stdout.split('\n')[0];
  await start();
  await cli('network', 'on'); // `vm create` asks for it; the namespace has no network anyway
  for (const [key, value] of Object.entries({ accel: opt.accel, network: 'isolated', image_sha256: image })) await cli('config', 'set', `vm.${key}`, value);
  await cli('vm', 'key');
  const images = path.join(readdirSync(path.join(root, 'state'), { recursive: true, withFileTypes: true })
    .filter((e) => e.name === 'id_ed25519' && path.basename(e.parentPath) === 'ssh').map((e) => path.dirname(e.parentPath))[0], 'images');
  mkdirSync(images, { recursive: true });
  copyFileSync(opt.image, path.join(images, `${image}.img`));

  const created = await json('vm', 'create', '--name', 'keep');
  id = (created.vm ?? created).server_id;
  report.accel = (await status()).accel;
  let guest = await boot();
  step('guest ready', { accel: report.accel, ...guest });

  {
    const open = session();
    await open.ready();
    const [qemu] = qemus();
    const old = daemon();
    await cli('daemon', 'restart');
    assert.notEqual(daemon(), old);
    assert(!alive(qemu));
    await until('the session to end', open.ended, 30);
    assert.equal((await status()).state, 'stopped');
    step('setting off: a restart shuts the guest down', { session_ended: true });
  }

  if (!opt['off-only']) {
    await cli('config', 'set', 'vm.keep_on_restart', 'true');
    await cli('vm', 'start', id);
    guest = await boot();
    step('guest ready with keep_on_restart', guest);

    for (const n of [1, 2, 3]) await survives(`daemon restart ${n}`, guest, async () => { await cli('daemon', 'restart'); });
    if (opt.next) await survives('daemon replaced by another build', guest, async () => {
      copyFileSync(opt.next, `${bin}.new`);
      renameSync(`${bin}.new`, bin);
      const before = report.bin_sha256;
      await cli('daemon', 'restart');
      const now = await sha(readlinkSync(`/proc/${daemon()}/exe`));
      assert.notEqual(now, before);
      return { from: before, to: now };
    });
    await survives('daemon killed, guest alone for 10 s', guest, async (pid) => {
      await crash(pid);
      await sleep(10_000);
      const alone = await job(guest);
      await start();
      return { steps_before_daemon: alone.job_steps };
    });
    await survives('daemon killed while the guest was paused', guest, async (pid) => {
      await crash(pid);
      await qmp('stop');
      await sleep(3000);
      await start();
    }, 30);

    // Data the guest synced before each loss must still be there afterwards.
    const mark = (text) => ssh(`echo ${text} > mark; sync mark`);
    await mark('one');
    const [lost] = qemus();
    await crash(daemon());
    process.kill(lost, 'SIGKILL');
    await until('QEMU exit', () => !alive(lost), 10, 50);
    await start();
    assert.equal((await status()).state, 'stopped');
    await cli('vm', 'start', id);
    guest = await boot();
    assert.equal(await ssh('cat mark'), 'one');
    step('QEMU and daemon killed: reported as stopped, starts again', { ...guest, synced_data: 'intact' });

    // A guest that cannot be taken over is left alone and shown, not killed.
    await mark('two');
    const unmanaged = async (reason) => {
      const vm = await status(); // waits for the takeover attempt
      assert.equal(vm.state, 'unmanaged');
      assert.match(vm.last_error, reason);
      for (const command of ['start', 'stop', 'rm', 'checkpoint']) await assert.rejects(cli('vm', command, id), `vm ${command} claimed success`);
      assert.deepEqual(qemus(), [hung]);
      return vm.last_error;
    };
    const [hung] = qemus();
    const recovery = session();
    await recovery.ready();
    await crash(daemon());
    process.kill(hung, 'SIGSTOP');
    const at = Date.now();
    await start();
    const last_error = await unmanaged(/could not be taken over/);
    const reported_ms = Date.now() - at;
    process.kill(hung, 'SIGCONT');
    await cli('vm', 'start', id);
    assert(await running(hung));
    step('QEMU does not answer: left alone as unmanaged, `vm start` takes it over later',
      { reported_ms, last_error, session: await recovery.close(), ...await job(guest) });

    await crash(daemon());
    const record = path.join(vmDir(), 'qemu-process.json');
    writeFileSync(record, JSON.stringify({ ...JSON.parse(readFileSync(record)), kept: 99 }));
    await start();
    const refused = await unmanaged(/incompatible/);
    await cli('vm', 'stop', '--force', id);
    assert.deepEqual(qemus(), []);
    assert.equal((await status()).state, 'stopped');
    await cli('vm', 'start', id);
    guest = await boot();
    assert.equal(await ssh('cat mark'), 'two');
    step('left by an incompatible version: refused, `vm stop --force` ends it, starts again', { last_error: refused, ...guest, synced_data: 'intact' });

    await survives('daemon restart after the recoveries', guest, async () => { await cli('daemon', 'restart'); });
    let began = Date.now();
    await cli('vm', 'checkpoint', id);
    await cli('vm', 'stop', id);
    assert.deepEqual(qemus(), []);
    step('checkpoint and stop of a guest taken over', { ms: Date.now() - began });

    await cli('vm', 'start', id);
    guest = await boot();
    await cli('daemon', 'restart');
    began = Date.now();
    const last = daemon();
    await cli('daemon', 'stop');
    await until('daemon exit', () => !alive(last), 60);
    assert.deepEqual(qemus(), []);
    step('daemon stop still shuts the guest down', { ms: Date.now() - began });

    // As the main process of a systemd service, which would kill QEMU.
    spawn('sh', ['-c', 'SYSTEMD_EXEC_PID=$$ exec "$0" "$@"', bin, '--state-dir', path.join(root, 'state'), '--instance', 'vm-keep', '--no-tray', 'daemon', 'run'], { stdio: 'ignore' });
    await until('the daemon', daemon, 10);
    await sleep(2000);
    await cli('vm', 'start', id);
    assert.equal((await status()).survives_restart, false);
    step('under systemd the guest stays tied to the daemon');
  }
  report.ok = true;
} catch (error) {
  report.error = error.stack;
  console.error(error);
  console.error(spawnSync('sh', ['-c', `find ${root}/state -name daemon.log | xargs tail -n 40`], { encoding: 'utf8' }).stdout);
  process.exitCode = 1;
} finally {
  for (const pid of [daemon(), ...qemus()]) if (pid) try { process.kill(pid, 'SIGKILL'); } catch {}
  writeFileSync(path.join(root, 'report.json'), `${JSON.stringify(report, null, 2)}\n`);
}
