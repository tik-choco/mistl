// Everyday use during a self-update: one daemon with a working QEMU guest ([vm]
// keep_on_restart) and a model that is answering. The updater has to wait for
// the answer, then restart by itself, and the guest, an SSH connection into it
// and the model have to come through; also when the new version turns out bad.
// It runs in namespaces of its own without network, and only a temporary
// directory is writable (the test refuses to start otherwise). The only
// "GitHub" is a server in this script; the binaries under test are unmodified.
// Linux x86_64, needs bwrap, openssl, cc, qemu, ssh, the VM base image and a
// cache filled by `mistl lm pull qwen3` or test-lm-e2e. TCG is enough.
//   MISTL_BUILD_CHANNEL=stable cargo build --profile lab   (version edited, twice)
//   node scripts/test-update-busy-e2e.mjs <old-binary> <new-binary> --image IMG --cache DIR
// Options: --out FILE, KEEP=1. Takes about 20 minutes: the updater's own
// waiting times are not shortened.
import assert from 'node:assert/strict';
import { execFile, spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { accessSync, constants, copyFileSync, cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:https';
import { cpus, release as kernel, tmpdir } from 'node:os';
import path from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { parseArgs, promisify } from 'node:util';

const { values: opt, positionals } = parseArgs({ allowPositionals: true, options: {
  image: { type: 'string' }, cache: { type: 'string' }, out: { type: 'string' },
} });
assert(positionals.length === 2 && opt.image && opt.cache, 'usage: test-update-busy-e2e.mjs <old-binary> <new-binary> --image IMG --cache DIR [--out FILE]');

if (!process.env.MISTL_E2E_ROOT) {
  const out = opt.out && path.resolve(opt.out);
  if (out) accessSync(path.dirname(out), constants.W_OK);
  const [old, next, image, cache] = [...positionals, opt.image, opt.cache].map((p) => realpathSync(p));
  const script = realpathSync(fileURLToPath(import.meta.url));
  const node = realpathSync(process.execPath);
  const root = realpathSync(mkdtempSync(path.join(tmpdir(), 'mistl-busy-')));
  for (const dir of ['home', 'tmp']) mkdirSync(path.join(root, dir));
  // A copy, so that the model store under test is the only one that can change.
  cpSync(cache, path.join(root, 'cache'), { recursive: true, verbatimSymlinks: true });
  const hosts = path.join(root, 'hosts');
  writeFileSync(hosts, '127.0.0.1 localhost github.com api.github.com\n');
  const r = spawnSync('bwrap', ['--unshare-user', '--uid', '0', '--gid', '0', '--unshare-pid', '--unshare-net', '--unshare-ipc',
    '--die-with-parent', '--cap-drop', 'ALL', '--ro-bind', '/', '/', '--proc', '/proc',
    // A read-only mount does not stop writes to a device or a connection to a socket.
    '--dev', '/dev', '--dev-bind-try', '/dev/kvm', '/dev/kvm', '--tmpfs', '/run', '--tmpfs', '/tmp',
    // ssh refuses the system's configuration, its owner being unknown here.
    '--tmpfs', '/etc/ssh', '--ro-bind', hosts, '/etc/hosts',
    // The inputs may be in /tmp themselves.
    ...[script, node, old, next, image].flatMap((file) => ['--ro-bind', file, file]),
    '--bind', root, root, '--chdir', root, node, script, old, next, '--image', image, '--cache', path.join(root, 'cache')],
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
  // Trust the mounts, not the variable, see test-vm-keep-e2e.mjs.
  const reachable = (at) => { try { statSync(at); return true; } catch (error) { return !['EACCES', 'ENOENT'].includes(error.code); } };
  const own = [root, '/proc', '/dev', '/run', '/tmp', '/etc/ssh'];
  const writable = readFileSync('/proc/self/mountinfo', 'utf8').trim().split('\n').map((line) => line.split(' '))
    .filter((fields) => fields[5].split(',').includes('rw'))
    .map((fields) => fields[4].replace(/\\(\d{3})/g, (_, octal) => String.fromCharCode(parseInt(octal, 8))))
    .filter((at) => !own.some((dir) => at === dir || at.startsWith(`${dir}/`)) && reachable(at));
  assert.deepEqual(writable, [], 'not isolated: the host is writable at these mount points');
}

const [old, next] = positionals;
const run = promisify(execFile);
const sha = (file) => createHash('sha256').update(readFileSync(file)).digest('hex');
const versionOf = (bin) => spawnSync(bin, ['--version'], { encoding: 'utf8' }).stdout.split(/\s+/)[1];
const [from, to] = [versionOf(old), versionOf(next)];
// All answer --version like a good release. The first is the new version but dies
// after 25 s, with the guest in hand; the others crash at once as a daemon.
const [dying, crashing, waiting] = ['97.0.0', '98.0.0', '99.0.0'];
const began = Date.now();
const seconds = (since, until = Date.now()) => Number(((until - since) / 1000).toFixed(1));
const report = { versions: { from, to }, sha256: { [from]: sha(old), [to]: sha(next), image: sha(opt.image) },
  kernel: kernel(), cpus: cpus().length, qemu: spawnSync('qemu-system-x86_64', ['--version'], { encoding: 'utf8' }).stdout.split('\n')[0], steps: [] };
const step = (name, detail = {}) => {
  const entry = { name, at_s: seconds(began), ...detail };
  report.steps.push(entry);
  console.log(JSON.stringify(entry));
};
async function until(what, check, limit, every = 500) {
  const end = Date.now() + limit * 1000;
  for (let last; ; await sleep(every)) {
    try { const value = await check(); if (value) return value; } catch (error) { last = error; }
    if (Date.now() > end) throw new Error(`timed out: ${what}${last ? `: ${last.message}` : ''}`);
  }
}

// What "GitHub" currently offers as the newest release, and what was asked for.
let published = from;
const requests = new Set();
async function releases() {
  const dir = path.join(root, 'release');
  mkdirSync(dir);
  const tool = (cmd, ...args) => { const r = spawnSync(cmd, args, { cwd: dir, encoding: 'utf8' }); assert.equal(r.status, 0, r.stderr); };
  // A certificate authority for this run only.
  tool('openssl', 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '2', '-subj', '/CN=mistl e2e CA', '-keyout', 'ca.key', '-out', 'ca.pem');
  tool('openssl', 'req', '-newkey', 'rsa:2048', '-nodes', '-subj', '/CN=github.com', '-keyout', 'tls.key', '-out', 'tls.csr');
  writeFileSync(path.join(dir, 'ext'), 'subjectAltName=DNS:github.com,DNS:api.github.com\nbasicConstraints=CA:FALSE\n');
  tool('openssl', 'x509', '-req', '-in', 'tls.csr', '-CA', 'ca.pem', '-CAkey', 'ca.key', '-CAcreateserial', '-days', '2', '-extfile', 'ext', '-out', 'tls.pem');

  const inner = path.join(dir, 'inner');
  copyFileSync(next, inner);
  const bad = { [dying]: `alarm(25); execv("${inner}", v)`, [crashing]: 'raise(SIGSEGV)', [waiting]: 'raise(SIGSEGV)' };
  for (const [version, daemon] of Object.entries(bad)) {
    writeFileSync(path.join(dir, `bad-${version}.c`), `#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>
int main(int n, char **v) {
  if (n > 1 && !strcmp(v[1], "--version")) return puts("mistl ${version} stable") < 0;
  ${daemon};
  return 1;
}
`);
    tool('cc', '-o', `bad-${version}`, `bad-${version}.c`);
  }
  const offers = {};
  for (const [version, bin] of [[from, old], [to, next], ...Object.keys(bad).map((v) => [v, path.join(dir, `bad-${v}`)])]) {
    const name = `mistl-v${version}-x86_64-unknown-linux-gnu`;
    const at = path.join(dir, version);
    mkdirSync(path.join(at, 'pack'), { recursive: true });
    copyFileSync(bin, path.join(at, name));
    copyFileSync(bin, path.join(at, 'pack', 'mistl'));
    writeFileSync(path.join(at, 'pack', 'README.md'), 'test\n');
    tool('tar', 'czf', path.join(at, `${name}.tar.gz`), '-C', path.join(at, 'pack'), 'mistl', 'README.md');
    const files = [name, `${name}.tar.gz`];
    writeFileSync(path.join(at, 'SHA256SUMS.txt'), files.map((f) => `${sha(path.join(at, f))}  ${f}\n`).join(''));
    offers[version] = [...files, 'SHA256SUMS.txt'];
  }
  const offer = (version) => {
    const url = 'https://github.com/tik-choco/mistl/releases';
    return { tag_name: `v${version}`, name: `v${version}`, draft: false, prerelease: false, html_url: `${url}/tag/v${version}`,
      assets: offers[version].map((f) => ({ name: f, size: statSync(path.join(dir, version, f)).size, browser_download_url: `${url}/download/v${version}/${f}` })) };
  };
  const server = createServer({ key: readFileSync(path.join(dir, 'tls.key')), cert: readFileSync(path.join(dir, 'tls.pem')) }, (req, res) => {
    requests.add(`${req.headers.host}${req.url}`);
    const [, version, file] = req.url.match(/^\/tik-choco\/mistl\/releases\/download\/v([^/]+)\/([^/]+)$/) ?? [];
    if (req.url === '/repos/tik-choco/mistl/releases/latest') return res.end(JSON.stringify(offer(published)));
    if (offers[version]?.includes(file)) return res.end(readFileSync(path.join(dir, version, file)));
    res.statusCode = 404;
    res.end('{}');
  });
  await new Promise((r, e) => server.once('error', e).listen(8443, '127.0.0.1', r));
  // Port 443 is off limits without privileges, so mistl's connect() to it goes to this server.
  writeFileSync(path.join(dir, 'port.c'), `#define _GNU_SOURCE
#include <dlfcn.h>
#include <netinet/in.h>
int connect(int fd, const struct sockaddr *a, socklen_t n) {
  int (*real)(int, const struct sockaddr *, socklen_t) = dlsym(RTLD_NEXT, "connect");
  const struct sockaddr_in *in = (const struct sockaddr_in *)a;
  if (a->sa_family == AF_INET && in->sin_port == htons(443) && in->sin_addr.s_addr == htonl(INADDR_LOOPBACK)) {
    struct sockaddr_in to = *in;
    to.sin_port = htons(8443);
    return real(fd, (struct sockaddr *)&to, sizeof to);
  }
  return real(fd, a, n);
}
`);
  tool('cc', '-shared', '-fPIC', '-o', 'port.so', 'port.c', '-ldl');
  return { SSL_CERT_FILE: path.join(dir, 'ca.pem'), LD_PRELOAD: path.join(dir, 'port.so') };
}

const env = { PATH: process.env.PATH, HOME: process.env.HOME, TMPDIR: process.env.TMPDIR, MISTLM_CACHE_DIR: opt.cache, RUST_LOG: 'mistl=info', ...await releases() };
const state = path.join(root, 'state');
const installed = path.join(root, 'bin', 'mistl');
mkdirSync(path.dirname(installed));
copyFileSync(old, installed);
// The CLI to ask with. The installed file may be a bad version, or just being replaced.
let asking = installed;
const global = ['--state-dir', state, '--instance', 'busy', '--no-tray'];
// Not the sync variant: the release server lives in this process.
const cli = async (...args) => (await run(asking, [...global, ...args], { env, maxBuffer: 16 << 20, timeout: 400_000 })).stdout.trim();
const json = async (...args) => { const out = await cli(...args); return JSON.parse(out.slice(out.indexOf('{'), out.lastIndexOf('}') + 1)); };
const daemon = () => json('daemon', 'status');
const update = () => json('update', 'status');

const alive = (pid) => { try { return readFileSync(`/proc/${pid}/stat`, 'utf8').split(') ')[1][0] !== 'Z'; } catch { return false; } };
const pids = (test) => readdirSync('/proc').filter((p) => /^\d+$/.test(p) && alive(p)).filter((p) => {
  try { return test(readFileSync(`/proc/${p}/cmdline`, 'utf8').split('\0')); } catch { return false; }
}).map(Number);
const qemus = () => pids((args) => /qemu-system/.test(args[0]));
const engines = () => pids((args) => args[0].startsWith(opt.cache));
/** Every file of the model and the engine: a new download or a repair would show. */
const cached = () => ['engines', 'models'].flatMap((top) => readdirSync(path.join(opt.cache, top), { recursive: true, withFileTypes: true })
  .filter((e) => e.isFile()).map((e) => path.join(e.parentPath, e.name))).sort().map((file) => {
  const s = statSync(file, { bigint: true });
  return `${file} ${s.ino} ${s.size} ${s.mtimeNs} ${s.ctimeNs}`;
});

// The guest: a job that counts and hashes without a break, and one SSH
// connection that stays open from the first step to the last.
let id;
let sshArgs;
const vm = async () => (await json('vm', '--json', 'ls')).vms.find((v) => v.server_id === id);
const ssh = async (command, timeout = 60_000) => (await run('ssh', [...sshArgs, command], { timeout, maxBuffer: 64 << 20 })).stdout.trim();
async function boot() {
  const at = Date.now();
  const [key] = readdirSync(state, { recursive: true, withFileTypes: true }).filter((e) => e.name === 'id_ed25519' && path.basename(e.parentPath) === 'ssh');
  sshArgs = ['-p', String((await vm()).ssh_port), '-i', path.join(key.parentPath, key.name), '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=10',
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
  return { bootId: await ssh('cat /proc/sys/kernel/random/boot_id'), ssh_after_s: seconds(at) };
}
function connection() {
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
    kill: () => child.kill(),
    /** Nothing was lost so far, and it still speaks. Returns the longest silence since `at`. */
    async check(at = 0) {
      const count = lines.length;
      await until('SSH output', () => ended || lines.length > count + 5, 60);
      assert(!ended, 'the SSH connection ended');
      lines.forEach((line, i) => assert.equal(line[2], i + 1, 'lines were lost'));
      assert.equal(new Set(lines.map((line) => line[1])).size, 1);
      const recent = lines.filter((line) => line[0] >= at);
      const gap = Math.max(...recent.slice(1).map((line, i) => line[0] - recent[i][0]));
      assert(gap < 10_000, `the connection was silent for ${gap} ms`);
      return { ssh_lines: lines.length, ssh_longest_silence_ms: gap };
    },
  };
}
async function job(guest) {
  const [bootId, ...rows] = (await ssh('cat /proc/sys/kernel/random/boot_id job.log')).split('\n');
  assert.equal(bootId, guest.bootId, 'the guest rebooted');
  let hash = 'start';
  rows.forEach((row, i) => {
    hash = createHash('sha256').update(`${hash} ${i + 1}\n`).digest('hex');
    assert.equal(row.split(' ')[2], hash);
  });
  return { guest_job_steps: rows.length, guest_uptime_s: Number(rows.at(-1).split(' ')[1]) };
}

const API = 'http://127.0.0.1:6503/v1';
const MODEL = 'qwen3:0.6b';
const SUM = 'What is 17 + 26? Answer with the number only.';
const tokens = (text) => (text.match(/"content":"/g) || []).length;
/** A streamed answer through the daemon. One slow thread makes it outlast the updater's delays. */
function ask(content) {
  const answer = { text: '', start: Date.now() };
  answer.done = (async () => {
    const response = await fetch(`${API}/chat/completions`, { method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: MODEL, stream: true, messages: [{ role: 'user', content }] }) });
    assert.equal(response.status, 200);
    const decoder = new TextDecoder();
    for await (const chunk of response.body) answer.text += decoder.decode(chunk, { stream: true });
    assert.match(answer.text, /\[DONE\]/, 'the answer was cut off');
    answer.end = Date.now();
  })().catch((error) => { answer.error = error; });
  return answer;
}

let guest;
let open;
/** The guest, the connection and the model came through; only the daemon is another one. */
async function survived({ since, qemu, engine, files }) {
  const back = await until('the guest in `vm ls`', async () => { const v = await vm(); return v.state === 'running' && v; }, 60, 100);
  const guest_managed_after_s = seconds(since);
  assert.deepEqual([back.pid, back.survives_restart], [qemu, true]);
  assert.deepEqual(qemus(), [qemu], 'the same single QEMU process');
  const inference = ask(SUM);
  await inference.done;
  assert(!inference.error, `no answer: ${inference.error}`);
  assert.match(inference.text, /4[^]*3/);
  assert.deepEqual(engines(), engine, 'the same engine process');
  assert.deepEqual(cached(), files, 'the model and the engine were not written again');
  return { guest_managed_after_s, first_answer_complete_after_s: seconds(since, inference.end), ...await open.check(since - 30_000), ...await job(guest) };
}
/** Waits for the daemon that comes after `before`, and how long none answered. */
async function successor(before, version, limit) {
  let last = Date.now();
  const now = await until(`v${version}`, async () => {
    const s = await daemon();
    if (s.pid === before.pid) last = Date.now();
    return s.pid !== before.pid && s.version === version && s;
  }, limit, 100);
  return { now, gone: last, no_daemon_for_s: seconds(last) };
}
/** The next regular check would be hours away; a restart brings it forward. */
async function offer(version) {
  published = version;
  const before = await daemon();
  await cli('daemon', 'restart');
  const { now } = await successor(before, before.version, 60);
  asking = next; // the installed file is about to be a bad version
  await until('the guest', async () => (await vm()).state === 'running', 60);
  await until(`v${version} to be staged`, async () => (await update()).staged === version, 180);
  return now;
}

try {
  spawn(installed, [...global, 'daemon', 'run'], { env, stdio: 'ignore' });
  await until('the daemon', daemon, 20);
  await cli('network', 'on'); // updates, AI and `vm create` ask for it; there is no network anyway
  await until('ON', async () => (await daemon()).network.state === 'on', 30);
  for (const [key, value] of Object.entries({ 'vm.accel': 'auto', 'vm.network': 'isolated', 'vm.image_sha256': report.sha256.image, 'vm.keep_on_restart': true,
    'ai.api_listen': new URL(API).host, 'ai.request_timeout_secs': 900 })) await cli('config', 'set', key, String(value));
  await cli('vm', 'key');
  const [key] = readdirSync(state, { recursive: true, withFileTypes: true }).filter((e) => e.name === 'id_ed25519' && path.basename(e.parentPath) === 'ssh');
  const images = path.join(path.dirname(key.parentPath), 'images');
  mkdirSync(images, { recursive: true });
  copyFileSync(opt.image, path.join(images, `${report.sha256.image}.img`));
  id = (await json('vm', '--json', 'create', '--name', 'busy', '--memory', '1024', '--cpus', '1', '--disk', '10')).vm.server_id;
  guest = await boot();
  open = connection();
  await open.check();
  report.accel = (await vm()).accel;
  await cli('lm', 'serve', 'qwen3', '--threads', '1', '--device', 'cpu');
  await cli('ai', 'serve', 'start');
  const [qemu] = qemus();
  const engine = engines();
  const files = cached();
  const kept = { qemu, engine, files };
  assert.equal(engine.length, 1);
  step(`v${from}: guest working, SSH open, model served`, { accel: report.accel, ssh_after_s: guest.ssh_after_s });

  let before = await daemon();
  assert.equal(before.version, from);
  const answer = ask('Count from 1 to 900 in digits, one number per line. Do not stop early and do not skip any number.');
  await until('the first tokens', () => tokens(answer.text) > 5 || answer.error, 60);
  published = to;
  for (const name of ['auto_apply', 'auto_restart', 'auto_check']) await cli('config', 'set', `update.${name}`, 'true');
  await until('the download', async () => (await update()).staged === to, 120);
  const staged = Date.now();
  step(`v${to} downloaded while the model answers and the guest works`, { after_s: seconds(answer.start) });
  let held;
  while (!answer.end && !answer.error) {
    const u = await update();
    assert.equal((await daemon()).pid, before.pid, 'restarted during inference');
    if (u.last_result?.includes('waits for')) held ??= { reason: u.last_result, blocked_by: u.restart_blocked_by, after_s: seconds(staged) };
    await sleep(1000);
  }
  assert(!answer.error, `the answer broke: ${answer.error}`);
  assert(held?.blocked_by.some((b) => b.kind === 'ai'), 'the answer ended before the restart was due');
  const last = await update();
  step('the restart waited and the answer is complete', { held, answer_s: seconds(answer.start, answer.end), chunks: tokens(answer.text),
    after_download_s: seconds(staged, answer.end), still_blocked_by: last.restart_blocked_by });
  // The restart needs nobody: not the guest to stop and not a command.
  const arrival = await successor(before, to, 240).catch(async (error) => {
    const { last_result, restart_blocked_by } = await update();
    throw new Error(`${error.message}; ${JSON.stringify({ last_result, restart_blocked_by })}`);
  });
  assert.equal(sha(installed), sha(next));
  step(`restarted into v${to} by itself`, { after_answer_s: seconds(answer.end), no_daemon_for_s: arrival.no_daemon_for_s, ...await survived({ since: arrival.gone, ...kept }) });

  for (const [version, what] of [[dying, 'took the guest over and died 25 s later'], [crashing, 'crashed at startup']]) {
    before = await offer(version);
    const short = ask('Count from 1 to 400 in digits, one number per line. Do not stop early and do not skip any number.');
    await short.done;
    assert(!short.error, `the answer broke: ${short.error}`);
    const took = version === dying && await until('the guest in the hands of the bad version', async () => {
      const s = await daemon();
      return s.pid !== before.pid && (await vm()).state === 'running' && s;
    }, 240, 200);
    const gone = took ? await until('its end', () => !alive(took.pid) && Date.now(), 60, 50) : undefined;
    const back = await successor(took || before, to, 240);
    const since = gone ?? back.gone;
    assert.equal((await until('the rejected version', async () => (await update()).rejected, 60)).version, version);
    asking = installed;
    assert.equal(sha(installed), sha(next), 'the working version is back in its place');
    step(`v${version} ${what}: v${to} came back by itself`, { after_answer_s: seconds(short.end), reason: (await update()).rejected.reason,
      daemon_back_after_s: seconds(since, back.gone + back.no_daemon_for_s * 1000), ...await survived({ since, ...kept }) });
  }
  // The version that failed is not tried again.
  const steady = await daemon();
  await sleep(130_000);
  assert.equal((await daemon()).pid, steady.pid);
  assert.equal((await update()).staged, null);
  step('the rejected version is not tried again within 130 s', await open.check());

  // Without the setting a guest still holds the restart.
  open.kill();
  await cli('vm', 'stop', id);
  assert.deepEqual(qemus(), []);
  await cli('config', 'set', 'vm.keep_on_restart', 'false');
  published = waiting;
  before = await daemon();
  await cli('daemon', 'restart');
  before = (await successor(before, to, 60)).now;
  await cli('vm', 'start', id);
  asking = next;
  const [tied] = qemus();
  await until('the update to wait for the guest', async () => (await update()).last_result?.includes('waits for'), 240);
  await sleep(130_000);
  const { last_result, restart_blocked_by } = await update();
  assert.deepEqual(restart_blocked_by.map((b) => b.kind), ['vm']);
  assert.equal((await daemon()).pid, before.pid);
  assert.deepEqual(qemus(), [tied]);
  step('keep_on_restart off: the next update waits for the guest', { last_result: last_result.replaceAll(id, '<id>') });

  const foreign = [...requests].filter((r) => !/^(api\.github\.com\/repos|github\.com)\/tik-choco\/mistl\//.test(r));
  assert.deepEqual(foreign, []);
  report.ok = true;
  console.log('\nPASS');
} catch (error) {
  report.error = error.message;
  console.error(error);
  console.error(spawnSync('sh', ['-c', `find ${state} -name daemon.log | xargs tail -n 60`], { encoding: 'utf8' }).stdout);
} finally {
  writeFileSync(path.join(root, 'report.json'), `${JSON.stringify(report, null, 2)}\n`);
  process.exit(report.ok ? 0 : 1); // whatever still runs ends with the PID namespace
}
