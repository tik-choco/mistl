// The first move from a published release without rollback protection, as
// docs/updates.md describes it, with a real QEMU guest (TCG is enough): the
// unmodified old release runs its own updater against a stand-in for GitHub in
// this script. Isolated home and state; no installed mistl, autostart entry or
// running daemon is touched. Linux x86_64, needs bwrap, openssl, cc, qemu, ssh
// and network access for the VM base image (about 600 MB, once per run).
//   <old-binary>  a published release, e.g. v0.4.0-beta.1, checksum verified
//   <new-binary>  MISTL_BUILD_CHANNEL=stable cargo build --profile lab, with a
//                 newer version in Cargo.toml
// Takes about 30 minutes: the updater's own waiting times are not shortened.
// ONLY=unprepared,guided,late,broken picks cases, KEEP=1 keeps the files.
// ONLY=kept is separate: updates under a running guest ([vm] keep_on_restart),
// for two builds of this checkout, e.g. stamped 0.9.0 and 0.9.1. 3 minutes.
// ONLY=state checks state compatibility and restore without a guest. Use two
// stable-channel builds of this checkout stamped 0.4.0-beta.2 and 0.4.0-beta.3.
import assert from 'node:assert/strict';
import { execFile, spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { appendFileSync, copyFileSync, cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, renameSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:https';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const [old, next] = process.argv.slice(2, 4).map(p => p && path.resolve(p));
assert(old && next, 'usage: test-migration-e2e.mjs <old-binary> <new-binary>');

if (!process.env.MISTL_E2E_ROOT) {
  const root = mkdtempSync(path.join(tmpdir(), 'mistl-migration-'));
  const hosts = path.join(root, 'hosts');
  writeFileSync(hosts, '127.0.0.1 localhost github.com api.github.com\n');
  // A PID namespace of its own: daemons and guests left running end with it.
  // ssh refuses the system's configuration there, its owner being unknown.
  const r = spawnSync('bwrap', ['--unshare-user', '--uid', '0', '--gid', '0', '--unshare-pid', '--die-with-parent',
    '--dev-bind', '/', '/', '--proc', '/proc', '--tmpfs', '/run/user', '--tmpfs', '/etc/ssh', '--ro-bind', hosts, '/etc/hosts',
    '--setenv', 'MISTL_E2E_ROOT', root, process.execPath, fileURLToPath(import.meta.url), old, next], { stdio: 'inherit' });
  if (process.env.KEEP) console.log(`kept ${root}`);
  else rmSync(root, { recursive: true, force: true });
  process.exit(r.status ?? 1);
}

const root = process.env.MISTL_E2E_ROOT;
const sleep = ms => new Promise(r => setTimeout(r, ms));
const t0 = Date.now();
const log = msg => console.log(`[${((Date.now() - t0) / 1000).toFixed(0)}s] ${msg}`);
const sha = file => createHash('sha256').update(readFileSync(file)).digest('hex');
const versionOf = bin => spawnSync(bin, ['--version'], { encoding: 'utf8' }).stdout.split(/\s+/)[1];
const [from, to, crashing] = [versionOf(old), versionOf(next), '99.0.0'];
const only = process.env.ONLY?.split(',');
async function waitFor(what, fn, ms, every = 1000) {
  const deadline = Date.now() + ms;
  let last;
  while (Date.now() < deadline) {
    try { const v = await fn(); if (v) return v; } catch (e) { last = e; }
    await sleep(every);
  }
  throw new Error(`timed out waiting for ${what}${last ? `: ${last.message}` : ''}`);
}

// What "GitHub" currently offers as the newest release, and what was fetched.
let published = from;
let crashFixture = crashing;
const requests = [];
async function releases() {
  const dir = path.join(root, 'release');
  mkdirSync(dir);
  const run = (cmd, args) => { const r = spawnSync(cmd, args, { cwd: dir, encoding: 'utf8' }); assert.equal(r.status, 0, r.stderr); };
  // A certificate authority for this run only, trusted next to the system's.
  run('openssl', ['req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '2', '-subj', '/CN=mistl e2e CA', '-keyout', 'ca.key', '-out', 'ca.pem']);
  run('openssl', ['req', '-newkey', 'rsa:2048', '-nodes', '-subj', '/CN=github.com', '-keyout', 'tls.key', '-out', 'tls.csr']);
  writeFileSync(path.join(dir, 'ext'), 'subjectAltName=DNS:github.com,DNS:api.github.com\nbasicConstraints=CA:FALSE\n');
  run('openssl', ['x509', '-req', '-in', 'tls.csr', '-CA', 'ca.pem', '-CAkey', 'ca.key', '-CAcreateserial', '-days', '2', '-extfile', 'ext', '-out', 'tls.pem']);
  const system = ['/etc/ssl/certs/ca-certificates.crt', '/etc/pki/tls/certs/ca-bundle.crt'].find(existsSync);
  writeFileSync(path.join(dir, 'bundle.pem'), readFileSync(path.join(dir, 'ca.pem'), 'utf8') + readFileSync(system, 'utf8'));

  // Answers --version like a good release and crashes as a daemon.
  writeFileSync(path.join(dir, 'crash.c'), `#include <signal.h>
#include <stdio.h>
#include <string.h>
int main(int n, char **v) {
  if (n > 1 && !strcmp(v[1], "--version")) return puts("mistl ${crashing} stable") < 0;
  return raise(SIGSEGV);
}
`);
  run('cc', ['-o', 'crash', 'crash.c']);
  const binaries = [[from, old], [to, next], [crashing, path.join(dir, 'crash')]];
  if (only?.includes('state')) {
    // Pass the probes, then change two saved files and fail at daemon startup.
    writeFileSync(path.join(dir, 'crash-state.c'), `#include <stdio.h>
#include <stdlib.h>
#include <string.h>
static int write_state(const char *name, const char *mode, const char *text) {
  const char *path = getenv(name);
  if (!path) return 0;
  FILE *file = fopen(path, mode);
  if (!file) return 0;
  int written = fputs(text, file) != EOF;
  return fclose(file) == 0 && written;
}
int main(int n, char **v) {
  if (n > 1 && !strcmp(v[1], "--version")) return puts("mistl ${crashing} stable") < 0;
  for (int i = 1; i + 1 < n; i++) {
    if (!strcmp(v[i], "daemon") && !strcmp(v[i + 1], "state-check"))
      return puts("{\\\"ok\\\":true,\\\"problems\\\":[]}") < 0;
  }
  if (!write_state("MISTL_E2E_CRASH_CONFIG", "a", "\\n# written by ${crashing}\\n[broken") ||
      !write_state("MISTL_E2E_CRASH_UI_STATE", "w", "{}")) {
    fputs("crash-state could not change both files\\n", stderr);
    return 2;
  }
  return 1;
}
`);
    run('cc', ['-o', 'crash-state-bin', 'crash-state.c']);
    binaries.push([crashing, path.join(dir, 'crash-state-bin'), 'crash-state']);
  }
  const offers = {};
  for (const [version, bin, fixture = version] of binaries) {
    const name = `mistl-v${version}-x86_64-unknown-linux-gnu`;
    const at = path.join(dir, fixture);
    mkdirSync(path.join(at, 'pack'), { recursive: true });
    copyFileSync(bin, path.join(at, name));
    copyFileSync(bin, path.join(at, 'pack', 'mistl'));
    writeFileSync(path.join(at, 'pack', 'README.md'), 'test\n');
    run('tar', ['czf', path.join(at, `${name}.tar.gz`), '-C', path.join(at, 'pack'), 'mistl', 'README.md']);
    const files = [name, `${name}.tar.gz`];
    writeFileSync(path.join(at, 'SHA256SUMS.txt'), files.map(f => `${sha(path.join(at, f))}  ${f}\n`).join(''));
    const url = `https://github.com/tik-choco/mistl/releases`;
    offers[fixture] = { tag_name: `v${version}`, name: `v${version}`, draft: false, prerelease: true, html_url: `${url}/tag/v${version}`,
      assets: [...files, 'SHA256SUMS.txt'].map(f => ({ name: f, size: statSync(path.join(at, f)).size, browser_download_url: `${url}/download/v${version}/${f}` })) };
  }
  const fixtureFor = version => version === crashing ? crashFixture : version;
  const server = createServer({ key: readFileSync(path.join(dir, 'tls.key')), cert: readFileSync(path.join(dir, 'tls.pem')) }, (req, res) => {
    requests.push(req.url);
    const [, version, file] = req.url.match(/^\/tik-choco\/mistl\/releases\/download\/v([^/]+)\/([^/]+)$/) ?? [];
    const fixture = fixtureFor(version);
    if (req.url.startsWith('/repos/tik-choco/mistl/releases?')) return res.end(JSON.stringify([offers[fixtureFor(published)]]));
    if (req.url === '/repos/tik-choco/mistl/releases/latest') return res.end(JSON.stringify(offers[fixtureFor(published)]));
    if (offers[fixture]?.assets.some(a => a.name === file)) return res.end(readFileSync(path.join(dir, fixture, file)));
    res.statusCode = 404;
    res.end('{}');
  });
  await new Promise((r, e) => server.once('error', e).listen(0, '127.0.0.1', r));
  // Port 443 is off limits without privileges, so mistl's connect() to
  // 127.0.0.1:443 goes to this server. The binaries stay as they are.
  writeFileSync(path.join(dir, 'port.c'), `#define _GNU_SOURCE
#include <dlfcn.h>
#include <netinet/in.h>
int connect(int fd, const struct sockaddr *a, socklen_t n) {
  int (*real)(int, const struct sockaddr *, socklen_t) = dlsym(RTLD_NEXT, "connect");
  const struct sockaddr_in *in = (const struct sockaddr_in *)a;
  if (a->sa_family == AF_INET && in->sin_port == htons(443) && in->sin_addr.s_addr == htonl(INADDR_LOOPBACK)) {
    struct sockaddr_in to = *in;
    to.sin_port = htons(${server.address().port});
    return real(fd, (struct sockaddr *)&to, sizeof to);
  }
  return real(fd, a, n);
}
`);
  run('cc', ['-shared', '-fPIC', '-o', 'port.so', 'port.c', '-ldl']);
  return { SSL_CERT_FILE: path.join(dir, 'bundle.pem'), LD_PRELOAD: path.join(dir, 'port.so') };
}

const home = path.join(root, 'home');
mkdirSync(home);
const env = { HOME: home, PATH: process.env.PATH, TMPDIR: root, RUST_LOG: 'mistl=info', ...await releases() };

let images;
class Box {
  constructor(name) {
    this.name = name;
    this.bin = path.join(root, name, 'bin', 'mistl');
    this.kept = path.join(root, name, 'kept-mistl');
    mkdirSync(path.dirname(this.bin), { recursive: true });
    copyFileSync(old, this.bin);
    this.state = path.join(root, name, 'state');
    this.args = ['--state-dir', this.state, '--instance', name, '--no-tray'];
    this.env = env;
  }
  log(msg) { log(`${this.name}: ${msg}`); }
  // Not spawnSync: the release server lives in this process.
  cli(args, timeout = 120000) {
    return new Promise((resolve, reject) => execFile(this.bin, [...this.args, ...args], { env: this.env, timeout }, (error, stdout, stderr) =>
      error ? reject(new Error(`mistl ${args.join(' ')}: ${stderr || error}`)) : resolve(stdout)));
  }
  async json(args, timeout) { const out = await this.cli(args, timeout); return JSON.parse(out.slice(out.indexOf('{'), out.lastIndexOf('}') + 1)); }
  daemon() { return this.json(['daemon', 'status'], 10000); }
  update() { return this.json(['update', 'status'], 15000); }
  set(key, value) { return this.cli(['config', 'set', `update.${key}`, String(value)]); }
  find(name) {
    const walk = dir => readdirSync(dir, { withFileTypes: true }).flatMap(e => {
      const p = path.join(dir, e.name);
      return e.name === name ? [p] : e.isDirectory() ? walk(p) : [];
    });
    return walk(path.join(root, this.name));
  }
  async start() {
    spawn(this.bin, [...this.args, 'daemon', 'run'], { env: this.env, stdio: 'ignore' });
    await waitFor('the daemon', () => this.daemon(), 20000);
    // Instances other than the installed one start offline, with updates off.
    await this.cli(['network', 'on']);
    this.before = await waitFor('ON', async () => { const s = await this.daemon(); return s.network.state === 'on' && s; }, 30000);
    assert.equal(this.before.version, from);
    this.did = await this.cli(['key', 'did']);
  }
  async guest() {
    if (images) {
      const to = path.join(this.state, path.relative(images.state, images.dir).replaceAll(images.name, this.name));
      cpSync(images.dir, to, { recursive: true });
    }
    const { vm } = await this.json(['vm', '--json', 'create', '--name', 'dummy', '--memory', '1024', '--cpus', '1', '--disk', '10'], 900000);
    this.vm = vm.server_id;
    const [dir] = this.find('images');
    images ??= { dir, state: this.state, name: this.name };
    await waitFor('SSH into the guest', () => this.ssh('echo kept > marker && sync && cat marker'), 900000, 5000);
    this.log(`guest ${this.vm} is up and has a file to keep`);
  }
  ssh(command) { return this.cli(['vm', 'ssh', this.vm, '--', command], 60000); }
  async vmState() { return (await this.json(['vm', '--json', 'ls'])).vms.find(v => v.server_id === this.vm)?.state; }
  async stopGuest() {
    await this.cli(['vm', 'stop', this.vm], 120000);
    await waitFor('the guest to stop', async () => await this.vmState() === 'stopped', 90000);
  }
  async guestKept(when) {
    await this.cli(['vm', 'start', this.vm], 120000);
    assert.match(await waitFor('SSH into the guest', () => this.ssh('cat marker'), 900000, 5000), /^kept$/m);
    this.log(`${when}: the guest starts and still has its file`);
  }
  // Nothing restarts while the old updater's 60 s delay and several of its
  // one-minute looks go by.
  async stays(seconds) {
    for (const end = Date.now() + seconds * 1000; Date.now() < end; await sleep(5000)) {
      assert.equal((await this.daemon()).pid, this.before.pid, 'the daemon restarted by itself');
      assert.equal(await this.vmState(), 'running');
    }
  }
  async arrived(version, ms) {
    const s = await waitFor(`v${version}`, async () => { const s = await this.daemon(); return s.version === version && s.pid !== this.before.pid && s; }, ms);
    assert.equal(await this.cli(['key', 'did']), this.did, 'same identity');
    return this.before = s;
  }
  // The documented way back, whatever state the new version left behind.
  putBack() {
    copyFileSync(this.kept, `${this.bin}.new`);
    renameSync(`${this.bin}.new`, this.bin);
    assert.equal(sha(this.bin), sha(old));
  }
  async startAgain() {
    await this.cli(['daemon', 'start'], 60000);
    await this.arrived(from, 30000);
  }
  async prepare() {
    await this.set('auto_restart', false);
    await this.set('auto_apply', false);
    copyFileSync(this.bin, this.kept);
    assert.equal(versionOf(this.kept), from);
  }
  async move() {
    const r = await this.json(['update', 'apply'], 300000);
    assert.deepEqual([r.updated, r.restart], [true, 'none']);
  }
  async end() { await this.cli(['daemon', 'stop']); await sleep(3000); }
}

// What happens to a user who does nothing.
async function unprepared() {
  const box = new Box('unprepared');
  await box.start();
  await box.guest();
  published = to;
  const at = Date.now();
  for (const key of ['auto_apply', 'auto_restart', 'auto_check']) await box.set(key, true);
  const { version } = await box.arrived(to, 400000);
  box.log(`v${from} restarted into v${version} by itself ${((Date.now() - at) / 1000).toFixed(0)} s after it could see the release; the guest is now ${await box.vmState()}`);
  assert.equal(await box.vmState(), 'stopped', 'the old updater does not wait for guests');
  assert.deepEqual(box.find('update-backup'), [], 'no copy of the old version');
  await box.guestKept('afterwards');
  await box.end();
}

// The documented steps, then an update that fails with the protection in place.
async function guided() {
  const box = new Box('guided');
  await box.start();
  await box.guest();
  await box.prepare();
  published = to;
  await box.set('auto_check', true);
  const { last_result } = await waitFor('the check', async () => { const u = await box.update(); return u.last_result?.includes(to) && u; }, 120000);
  await box.stays(150);
  assert.equal(sha(box.bin), sha(old));
  box.log(`prepared: "${last_result}", nothing replaced or restarted in 150 s, guest running`);
  await box.move();
  assert.equal(versionOf(box.bin), to);
  await box.cli(['status']);
  await box.stays(150);
  box.log('applied: new version on disk and runs --version; not restarted in 150 s, guest running');
  await box.stopGuest();
  await box.cli(['daemon', 'restart']);
  await box.arrived(to, 30000);
  const u = await box.update();
  assert.deepEqual([u.auto_apply, u.auto_restart], [false, false], 'settings kept');
  await box.guestKept(`restarted by hand into v${to}, same identity and settings`);
  for (const key of ['auto_apply', 'auto_restart']) await box.set(key, true);

  // The protection now works, through the complete automatic path.
  const asked = requests.length;
  published = crashing;
  // The next regular check would be hours away; a restart brings it forward.
  await box.cli(['daemon', 'restart']);
  await box.arrived(to, 60000);
  // The CLI on disk will be the crashing version soon.
  const exe = box.bin;
  box.bin = next;
  await box.cli(['vm', 'start', box.vm], 120000);
  const held = await waitFor('the update to wait for the guest', async () => { const u = await box.update(); return u.last_result?.includes('restart waits for') && u; }, 300000);
  assert(held.restart_blocked_by.some(b => b.kind === 'vm') && held.rollback_ready);
  await box.stays(130);
  box.log(`next update, one that crashes: "${held.last_result}", not restarted in 130 s`);
  const fetched = requests.slice(asked).map(r => path.basename(r));
  assert(fetched.some(f => f.endsWith('.tar.gz')));
  assert.equal(versionOf(exe), crashing);
  await box.stopGuest();
  await box.arrived(to, 300000);
  box.bin = exe;
  assert.equal(sha(box.bin), sha(next), 'the working version is back');
  const { rejected } = await box.update();
  assert.equal(rejected.version, crashing);
  box.log(`it ${rejected.reason}; v${to} came back by itself`);
  await box.guestKept('after that recovery');
  await box.end();
}

// Already downloaded by the old updater when the user reads the instructions.
async function late() {
  const box = new Box('late');
  await box.start();
  await box.guest();
  published = to;
  for (const key of ['auto_apply', 'auto_restart', 'auto_check']) await box.set(key, true);
  await waitFor('the download', async () => (await box.update()).staged === to, 120000);
  await box.set('auto_restart', false);
  await box.set('auto_apply', false);
  await box.stays(200);
  box.log('automatic restart switched off while one was due: none in 200 s, guest running');
  assert.equal(versionOf(box.bin), to, 'the old file is gone from its place');
  copyFileSync(`/proc/${box.before.pid}/exe`, box.kept);
  assert.equal(sha(box.kept), sha(old));
  await box.stopGuest();
  await box.cli(['daemon', 'restart']);
  await box.arrived(to, 30000);
  await box.guestKept(`old version kept from the running process, then moved to v${to}`);
  await box.stopGuest();
  await box.end();
  box.putBack();
  await box.startAgain();
  await box.guestKept(`back on v${from} after v${to} used the same state`);
  await box.end();
}

// The first version to have the protection does not start.
async function broken() {
  const box = new Box('broken');
  await box.start();
  await box.guest();
  await box.prepare();
  published = crashing;
  await box.move();
  assert.equal(versionOf(box.bin), crashing, 'a version that answers --version');
  await assert.rejects(box.cli(['status']));
  box.putBack();
  await box.cli(['status']);
  await box.stays(10);
  box.log('seen before the restart: `mistl status` fails; old file put back, daemon and guest untouched');
  await box.stopGuest();
  await box.cli(['daemon', 'restart']);
  await box.arrived(from, 30000);

  // Not noticed, or it only fails as a daemon. Its CLI may not work either;
  // the kept copy does.
  await box.move();
  const exe = box.bin;
  box.bin = box.kept;
  const error = await box.cli(['daemon', 'restart'], 90000).then(() => null, e => e);
  assert(error, 'the restart is reported as failed');
  await sleep(20000);
  await assert.rejects(box.daemon());
  box.log(`the daemon is down and stays down: ${error.message.trim().split('\n').pop()}`);
  box.bin = exe;
  box.putBack();
  await box.startAgain();
  await box.guestKept(`kept v${from} put back`);
  assert.equal((await box.update()).auto_apply, false, 'the release that failed is not fetched again');
  await box.end();
}

// An update and a failing one while the guest keeps working.
async function kept() {
  const box = new Box('kept');
  await box.start();
  await box.cli(['config', 'set', 'vm.keep_on_restart', 'true']);
  await box.guest();
  await box.prepare();
  const vm = async () => (await box.json(['vm', '--json', 'ls'])).vms.find(v => v.server_id === box.vm);
  const { pid, ssh_port: port } = await vm();
  const [key] = box.find('id_ed25519');
  // One connection throughout, without the CLI in between.
  const ssh = spawn('ssh', ['-p', port, '-i', key, '-o', 'BatchMode=yes', '-o', 'StrictHostKeyChecking=no', '-o', 'UserKnownHostsFile=/dev/null',
    '-o', 'LogLevel=ERROR', 'mistl@127.0.0.1', 'while read up _ < /proc/uptime; do echo "$up"; sleep 0.2; done'], { stdio: ['ignore', 'pipe', 'inherit'] });
  const seen = [];
  ssh.stdout.on('data', d => seen.push([Date.now(), Number(String(d).trim().split('\n').pop())]));
  const untouched = async what => {
    await waitFor('the guest', async () => { const v = await vm(); return v.state === 'running' && v.pid === pid && v.survives_restart; }, 60000);
    const count = seen.length;
    await waitFor('SSH output', () => seen.length > count + 5, 20000);
    assert.equal(ssh.exitCode, null);
    const gap = Math.max(...seen.slice(1).map((s, i) => s[0] - seen[i][0]));
    assert(seen.every((s, i) => !i || s[1] >= seen[i - 1][1]) && gap < 10000, `silent for ${gap} ms`);
    box.log(`${what}: same QEMU process and SSH connection, longest silence ${gap} ms, guest up ${seen.at(-1)[1]} s`);
  };
  await waitFor('SSH output', () => seen.length > 5, 60000);
  published = to;
  await box.cli(['update', 'apply', '--restart'], 300000);
  await box.arrived(to, 60000);
  await untouched(`updated to v${to}`);

  published = crashing;
  // The CLI on disk will be the crashing version.
  const exe = box.bin;
  box.bin = next;
  // It reports that another version than the staged one is running.
  await box.cli(['update', 'apply', '--restart'], 300000).catch(e => box.log(e.message.trim().split('\n').pop()));
  await waitFor('the rejected version', async () => (await box.update()).rejected?.version === crashing, 120000);
  box.bin = exe;
  await box.arrived(to, 60000);
  assert.equal(sha(box.bin), sha(next));
  await untouched(`v${crashing} crashed at startup and v${to} came back`);
  ssh.kill();
  await box.stopGuest();
  await box.end();
}

// Reject incompatible data, then exercise automatic and manual state restore.
async function state() {
  const box = new Box('state');
  const instance = path.join(box.state, 'stable', box.name);
  const config = path.join(instance, 'config', 'config.toml');
  const data = path.join(instance, 'data');
  const format = path.join(data, 'state-format.json');
  const uiState = path.join(data, 'ui-state.json');
  const manifestPath = path.join(data, 'update-backup', 'state', 'manifest.json');
  box.env = { ...env, MISTL_E2E_CRASH_CONFIG: config, MISTL_E2E_CRASH_UI_STATE: uiState };
  const manifest = () => JSON.parse(readFileSync(manifestPath, 'utf8'));
  const configEntry = snapshot => snapshot.files.find(f => f.root === 'config' && f.path === 'config.toml');
  const stop = async () => {
    const { pid } = await box.daemon();
    await box.cli(['daemon', 'stop']);
    await waitFor(`daemon ${pid} to exit`, () => !existsSync(`/proc/${pid}/exe`), 30000);
  };
  let configBefore, exeBefore, rollbackConfigSha;
  const steps = [
    ['Start old daemon', async () => {
      assert.deepEqual([from, to], ['0.4.0-beta.2', '0.4.0-beta.3']);
      await box.start();
      for (const key of ['auto_check', 'auto_apply', 'auto_restart']) await box.set(key, false);
      const status = await box.update();
      assert.deepEqual([status.auto_check, status.auto_apply, status.auto_restart], [false, false, false]);
      assert.deepEqual(JSON.parse(readFileSync(format, 'utf8')), { format: 1, written_by: from });
      configBefore = sha(config);
      exeBefore = sha(box.bin);
      assert.equal(exeBefore, sha(old));
      box.log(`v${from} running with networking on and automatic updates off, config ${configBefore}, executable ${exeBefore}`);
    }],
    ['Reject incompatible data and retry', async () => {
      writeFileSync(format, JSON.stringify({ format: 99, written_by: crashing }));
      published = to;
      await assert.rejects(box.cli(['update', 'apply'], 300000), /cannot use this instance's data: .*state format 99/);
      assert.equal(sha(box.bin), exeBefore, 'executable after rejection');
      assert.equal((await box.update()).rejected?.version, to);
      assert.equal((await box.daemon()).pid, box.before.pid);

      writeFileSync(format, JSON.stringify({ format: 1, written_by: from }));
      await box.move();
      const status = await box.update();
      assert.equal(status.staged, to);
      assert.equal(status.rejected, null);
      box.log(`format 99 rejected v${to} before replacement, and the manual retry staged it after restoring format 1`);
    }],
    ['Restart and check the snapshot', async () => {
      await box.cli(['daemon', 'restart']);
      await box.arrived(to, 60000);
      const snapshot = manifest();
      assert.deepEqual([snapshot.from, snapshot.to], [from, to]);
      assert.equal(configEntry(snapshot)?.sha256, configBefore, 'saved config.toml checksum');
      box.log(`v${to} running with a v${from} to v${to} snapshot containing config.toml`);
    }],
    ['Restore state after a crash', async () => {
      const before = sha(config);
      const uiBefore = readFileSync(uiState);
      assert.notEqual(uiBefore.toString(), '{}', 'ui-state.json must differ from the crashing release’s bytes');
      published = crashing;
      // Invoke the working CLI while the on-disk executable is the crash fixture.
      const exe = box.bin;
      box.bin = next;
      try {
        // The CLI reports a version mismatch after a successful rollback.
        await box.cli(['update', 'apply', '--restart'], 300000).catch(e => box.log(e.message.trim().split('\n').pop()));
        await box.arrived(to, 60000);
        const rejected = await waitFor(`v${crashing} to be rejected`, async () => {
          const { rejected } = await box.update();
          return rejected?.version === crashing && rejected;
        }, 120000);
        assert.match(rejected.reason, /crashed while starting \(exit status: 1\)/);
      } finally {
        box.bin = exe;
      }
      assert.equal(sha(box.bin), sha(next), 'executable after rollback');
      assert.equal(sha(config), before, 'config.toml after rollback');
      assert.deepEqual(readFileSync(uiState), uiBefore, 'ui-state.json after rollback');
      const snapshot = manifest();
      assert.deepEqual([snapshot.from, snapshot.to], [to, crashing]);
      rollbackConfigSha = configEntry(snapshot)?.sha256;
      assert.equal(rollbackConfigSha, before, 'latest saved config.toml checksum');
      const summary = readFileSync(path.join(data, 'daemon.log'), 'utf8').split('\n').findLast(line => line.includes('update: state restore'));
      assert(summary, 'restore summary in daemon.log');
      box.log(`v${to} recovered and both files match their earlier bytes\n${summary}`);
    }],
    ['Restore state by hand', async () => {
      await stop();
      appendFileSync(config, '\n[manual corruption\n');
      const summary = await box.json(['update', 'restore-state', '--json']);
      assert.deepEqual([summary.from, summary.to], [to, crashing]);
      assert(summary.restored >= 1, 'manual restore must write at least one file');
      assert.equal(sha(config), rollbackConfigSha, 'config.toml after manual restore');
      await box.cli(['daemon', 'start']);
      await box.arrived(to, 30000);
      await assert.rejects(box.cli(['update', 'restore-state']), /stop the daemon before restoring instance state/);
      await stop();
      box.log(`manual restore wrote ${summary.restored} file(s) and refused to run while the daemon was up`);
    }],
  ];

  const results = steps.map(([step]) => ({ step, result: 'SKIP', seconds: '-' }));
  try {
    for (const [i, [step, run]] of steps.entries()) {
      const at = Date.now();
      try {
        await run();
        results[i].result = 'PASS';
      } catch (error) {
        results[i].result = 'FAIL';
        box.log(`${step} failed: ${error.message}`);
        throw error;
      } finally {
        results[i].seconds = ((Date.now() - at) / 1000).toFixed(2);
      }
    }
  } finally {
    console.table(results);
  }
}

log(`v${from} (${sha(old).slice(0, 12)}) -> v${to} (${sha(next).slice(0, 12)})`);
for (const test of [unprepared, guided, late, broken, kept, state]) {
  published = from;
  crashFixture = test === state ? 'crash-state' : crashing;
  if (only ? only.includes(test.name) : test !== kept && test !== state) await test();
}
console.log('\nPASS');
process.exit(0);
