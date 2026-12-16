// Live check that a self-update waits for real inference and keeps the model:
// two stable-channel builds of this checkout, an isolated home and a network
// namespace whose only "GitHub" is a server in this script. Nothing reaches
// the internet, so a second download of the model or engine would fail. Linux,
// needs bwrap, openssl and cc, and a cache filled by `mistl lm` or test-lm-e2e:
//   MISTL_BUILD_CHANNEL=stable cargo build --profile lab   (version edited, twice)
//   node scripts/test-lm-update-e2e.mjs <old-binary> <new-binary> --cache DIR
// Takes about 10 minutes: the updater's own waiting times are not shortened.
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { chmodSync, copyFileSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:https';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const [old, next] = process.argv.slice(2, 4).map(p => p && path.resolve(p));
const cache = process.argv[4] === '--cache' && process.argv[5] && path.resolve(process.argv[5]);
assert(old && next && cache, 'usage: test-lm-update-e2e.mjs <old-binary> <new-binary> --cache DIR');

if (!process.env.MISTL_E2E_ROOT) {
  const root = mkdtempSync(path.join(tmpdir(), 'mistl-lm-update-'));
  const hosts = path.join(root, 'hosts');
  writeFileSync(hosts, '127.0.0.1 localhost github.com api.github.com\n');
  // A PID namespace of its own: whatever is left running ends with it.
  const r = spawnSync('bwrap', ['--unshare-user', '--uid', '0', '--gid', '0', '--unshare-net', '--unshare-pid', '--die-with-parent',
    '--dev-bind', '/', '/', '--proc', '/proc', '--tmpfs', '/run/user', '--ro-bind', hosts, '/etc/hosts',
    '--setenv', 'MISTL_E2E_ROOT', root, process.execPath, fileURLToPath(import.meta.url), old, next, '--cache', cache, ...process.argv.slice(6)], { stdio: 'inherit' });
  rmSync(root, { recursive: true, force: true });
  process.exit(r.status ?? 1);
}

const root = process.env.MISTL_E2E_ROOT;
const sleep = ms => new Promise(r => setTimeout(r, ms));
const t0 = Date.now();
const log = msg => console.log(`[${((Date.now() - t0) / 1000).toFixed(1)}s] ${msg}`);
const sha = file => createHash('sha256').update(readFileSync(file)).digest('hex');
const versionOf = bin => spawnSync(bin, ['--version'], { encoding: 'utf8' }).stdout.split(/\s+/)[1];
const target = versionOf(next);
const alive = pid => { try { process.kill(pid, 0); return true; } catch { return false; } };
async function waitFor(what, fn, ms, every = 500) {
  const deadline = Date.now() + ms;
  let last;
  while (Date.now() < deadline) {
    try { const v = await fn(); if (v) return v; } catch (e) { last = e; }
    await sleep(every);
  }
  throw new Error(`timed out waiting for ${what}${last ? `: ${last.message}` : ''}`);
}

// The release server, behind a certificate authority made for this run.
const requests = [];
async function releases() {
  const dir = path.join(root, 'release');
  mkdirSync(dir);
  const ssl = args => { const r = spawnSync('openssl', args, { cwd: dir, encoding: 'utf8' }); assert.equal(r.status, 0, r.stderr); };
  ssl(['req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '2', '-subj', '/CN=mistl e2e CA', '-keyout', 'ca.key', '-out', 'ca.pem']);
  ssl(['req', '-newkey', 'rsa:2048', '-nodes', '-subj', '/CN=github.com', '-keyout', 'tls.key', '-out', 'tls.csr']);
  writeFileSync(path.join(dir, 'ext'), 'subjectAltName=DNS:github.com,DNS:api.github.com\nbasicConstraints=CA:FALSE\n');
  ssl(['x509', '-req', '-in', 'tls.csr', '-CA', 'ca.pem', '-CAkey', 'ca.key', '-CAcreateserial', '-days', '2', '-extfile', 'ext', '-out', 'tls.pem']);
  const name = `mistl-v${target}-x86_64-unknown-linux-gnu`;
  mkdirSync(path.join(dir, 'pack'));
  copyFileSync(next, path.join(dir, 'pack', 'mistl'));
  writeFileSync(path.join(dir, 'pack', 'README.md'), 'test\n');
  copyFileSync(next, path.join(dir, name));
  assert.equal(spawnSync('tar', ['czf', path.join(dir, `${name}.tar.gz`), '-C', path.join(dir, 'pack'), 'mistl', 'README.md']).status, 0);
  const files = [name, `${name}.tar.gz`];
  writeFileSync(path.join(dir, 'SHA256SUMS.txt'), files.map(f => `${sha(path.join(dir, f))}  ${f}\n`).join(''));
  const base = `/tik-choco/mistl/releases/download/v${target}/`;
  const release = { tag_name: `v${target}`, prerelease: false, html_url: `https://github.com/tik-choco/mistl/releases/tag/v${target}`,
    assets: [...files, 'SHA256SUMS.txt'].map(f => ({ name: f, size: statSync(path.join(dir, f)).size, browser_download_url: `https://github.com${base}${f}` })) };
  const server = createServer({ key: readFileSync(path.join(dir, 'tls.key')), cert: readFileSync(path.join(dir, 'tls.pem')) }, (req, res) => {
    requests.push(`${req.headers.host}${req.url}`);
    if (req.url === '/repos/tik-choco/mistl/releases/latest') return res.end(JSON.stringify(release));
    const file = req.url.startsWith(base) && release.assets.find(a => req.url === base + a.name);
    if (!file) { res.statusCode = 404; return res.end('{}'); }
    res.end(readFileSync(path.join(dir, file.name)));
  });
  await new Promise((r, e) => server.once('error', e).listen(8443, '127.0.0.1', r));
  // Port 443 is off limits without privileges, so mistl's connect() is
  // pointed at 8443. The binaries under test stay as they are.
  writeFileSync(path.join(dir, 'port.c'), `#define _GNU_SOURCE
#include <dlfcn.h>
#include <netinet/in.h>
int connect(int fd, const struct sockaddr *a, socklen_t n) {
  int (*real)(int, const struct sockaddr *, socklen_t) = dlsym(RTLD_NEXT, "connect");
  if (a->sa_family == AF_INET && ((const struct sockaddr_in *)a)->sin_port == htons(443)) {
    struct sockaddr_in to = *(const struct sockaddr_in *)a;
    to.sin_port = htons(8443);
    return real(fd, (struct sockaddr *)&to, sizeof to);
  }
  return real(fd, a, n);
}
`);
  const cc = spawnSync('cc', ['-shared', '-fPIC', '-o', 'port.so', 'port.c', '-ldl'], { cwd: dir, encoding: 'utf8' });
  assert.equal(cc.status, 0, cc.stderr);
  return { SSL_CERT_FILE: path.join(dir, 'ca.pem'), LD_PRELOAD: path.join(dir, 'port.so') };
}

const server = await releases();
const home = path.join(root, 'home');
mkdirSync(home);
const env = { HOME: home, PATH: process.env.PATH, TMPDIR: root, MISTLM_CACHE_DIR: cache, ...server, RUST_LOG: 'mistl=info' };
const MODEL = 'qwen3:0.6b';
const count = n => `Count from 1 to ${n} in digits, one number per line. Do not stop early and do not skip any number.`;

// Every file of the installed model and engine: a new download, a repair or a
// rewrite would change the inode or a timestamp.
function cacheState() {
  const walk = dir => readdirSync(dir, { withFileTypes: true }).flatMap(e => {
    const p = path.join(dir, e.name);
    if (e.isDirectory()) return walk(p);
    const s = statSync(p, { bigint: true });
    return [`${path.relative(cache, p)} ${s.ino} ${s.size} ${s.mtimeNs} ${s.ctimeNs}`];
  });
  return ['engines', 'models'].flatMap(d => walk(path.join(cache, d))).sort();
}
const engines = () => readdirSync('/proc').filter(pid => {
  try { return /^\d+$/.test(pid) && readFileSync(`/proc/${pid}/cmdline`, 'utf8').startsWith(cache); } catch { return false; }
});

class Box {
  constructor(name, port) {
    Object.assign(this, { name, port, bin: path.join(root, name, 'bin', 'mistl'), api: `http://127.0.0.1:${port}/v1` });
    mkdirSync(path.dirname(this.bin), { recursive: true });
    copyFileSync(old, this.bin);
    chmodSync(this.bin, 0o755);
    this.args = ['--state-dir', path.join(root, name, 'state'), '--instance', name, '--no-tray'];
  }
  cli(args, timeout = 120000) {
    const r = spawnSync(this.bin, [...this.args, ...args], { env, encoding: 'utf8', timeout });
    if (r.status !== 0) throw new Error(`mistl ${args.join(' ')}: ${r.stderr || r.error}`);
    return r.stdout;
  }
  json(args, timeout) { const out = this.cli(args, timeout); return JSON.parse(out.slice(0, out.lastIndexOf('}') + 1)); }
  spawn(args) {
    const child = spawn(this.bin, [...this.args, ...args], { env, stdio: ['ignore', 'pipe', 'pipe'] });
    const job = { child, out: '', err: '', t: Date.now() };
    child.stdout.on('data', d => { job.out += d; });
    child.stderr.on('data', d => { job.err += d; });
    job.done = new Promise(r => child.once('exit', code => { job.code = code; job.secs = (Date.now() - job.t) / 1000; r(job); }));
    return job;
  }
  daemon() { return this.json(['daemon', 'status'], 10000); }
  update() { return this.json(['update', 'status'], 15000); }
  // One slow model thread makes real answers outlast the updater's delays.
  async start() {
    spawn(this.bin, [...this.args, 'daemon', 'run'], { env, stdio: 'ignore' });
    await waitFor('the daemon', () => this.daemon(), 20000);
    this.cli(['network', 'on']);
    await waitFor('ON', () => this.daemon().network.state === 'on', 30000);
    this.cli(['config', 'set', 'ai.api_listen', `127.0.0.1:${this.port}`]);
    this.cli(['config', 'set', 'ai.request_timeout_secs', '900']);
    this.cli(['lm', 'serve', 'qwen3', '--threads', '1']);
    this.cli(['ai', 'serve', 'start']);
    this.before = this.daemon();
    assert.equal(this.before.version, versionOf(old));
  }
  async stage() {
    for (const key of ['auto_apply', 'auto_restart', 'auto_check']) this.cli(['config', 'set', `update.${key}`, 'true']);
    const { staged } = await waitFor('the update to be staged', () => { const u = this.update(); return u.staged && u; }, 120000);
    assert.equal(staged, target);
    this.staged = Date.now();
    log(`${this.name}: v${target} staged by the running v${this.before.version}`);
  }
  chat(content, signal) {
    return fetch(`${this.api}/chat/completions`, { method: 'POST', signal, headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ model: MODEL, stream: true, messages: [{ role: 'user', content }] }) });
  }
  async restarted(ms) {
    const after = await waitFor('the new version', () => { const s = this.daemon(); return s.version === target && s; }, ms);
    assert.notEqual(after.pid, this.before.pid);
    return after;
  }
  stop() { this.cli(['lm', 'stop']); this.cli(['daemon', 'stop']); }
}

// Reads an SSE answer to its end, noting when the last token arrived.
async function read(response, job) {
  const decoder = new TextDecoder();
  for await (const chunk of response.body) {
    job.text += decoder.decode(chunk, { stream: true });
    job.last = Date.now();
  }
  job.ended = true;
}
const tokens = text => (text.match(/"content":"/g) || []).length;

async function duringInference() {
  const box = new Box('busy', 6501);
  await box.start();
  const files = cacheState();
  const engine = engines();
  const [session] = JSON.parse(box.cli(['lm', '--json', 'ps']));
  assert.equal(engine.length, 1);
  log(`busy: model served by engine pid ${engine[0]}, ${files.length} cached files recorded`);

  await box.stage();
  const job = { text: '', start: Date.now() };
  const reading = read(await box.chat(count(500)), job).catch(e => { job.error = e; });
  // Due after 60 s; stay well past that and past the next look at 120 s.
  let reason;
  while (!job.ended && !job.error) {
    const u = box.update();
    assert.equal(box.daemon().pid, box.before.pid, 'restarted during inference');
    if (u.last_result?.includes('waits for') && !reason) {
      reason = u.last_result;
      log(`busy: update status says "${reason}", restart_blocked_by ${JSON.stringify(u.restart_blocked_by)}`);
    }
    await sleep(1000);
  }
  await reading;
  assert(!job.error, `the stream broke: ${job.error}`);
  assert.match(job.text, /\[DONE\]/);
  assert.match(reason ?? '', /ai/);
  const secs = (job.last - job.start) / 1000;
  log(`busy: streamed answer complete after ${secs.toFixed(0)} s, ${tokens(job.text)} chunks (${(tokens(job.text) / secs).toFixed(1)}/s), ${((job.last - box.staged) / 1000).toFixed(0)} s after staging`);
  assert(job.last - box.staged > 65000, 'the answer ended before the restart was due');
  const chat = box.spawn(['ai', 'chat', count(200), '--model', MODEL]);
  await chat.done;
  assert.equal(chat.code, 0, chat.err);
  const idle = Date.now();
  assert.equal(box.daemon().pid, box.before.pid);
  log(`busy: \`mistl ai chat\` sent right after it also complete after ${chat.secs.toFixed(0)} s, ${chat.out.length} characters`);

  // Idle now, but the model stays served, something polls the API and a chat
  // talks to the engine without the daemon. None of it may hold the restart.
  const direct = box.spawn(['lm', 'run', 'qwen3', count(1000)]);
  const polling = setInterval(() => fetch(`${box.api}/models`).catch(() => {}), 2000);
  const after = await box.restarted(200000);
  clearInterval(polling);
  log(`busy: restarted into v${after.version} ${((Date.now() - idle) / 1000).toFixed(0)} s after the last answer, with the model served and GET /v1/models polled`);
  assert.equal(direct.code, undefined, 'the direct chat ended before the restart');
  await direct.done;
  assert.equal(direct.code, 0, direct.err);
  log(`busy: \`mistl lm run\` ran through the restart, complete after ${direct.secs.toFixed(0)} s, ${direct.out.length} characters`);

  assert.deepEqual(engines(), engine, 'the same engine process keeps running');
  assert.equal(JSON.parse(box.cli(['lm', '--json', 'ps']))[0].id, session.id);
  const sum = 'What is 17 + 26? Answer with the number only.';
  assert.match(box.cli(['ai', 'chat', sum, '--model', MODEL]), /43/);
  const again = { text: '' };
  await read(await box.chat(sum), again);
  assert.match(again.text, /\[DONE\]/);
  box.cli(['lm', 'stop']);
  assert.match(box.cli(['lm', 'run', 'qwen3', sum]), /43/);
  assert.deepEqual(cacheState(), files, 'the model and the engine were not written again');
  log('busy: new version answers through the CLI, the API and a fresh engine; cached files unchanged');
  box.stop();
}

async function abandoned() {
  const box = new Box('gone', 6502);
  await box.start();
  await box.stage();
  const abort = new AbortController();
  const job = { text: '' };
  const reading = read(await box.chat(count(2000), abort.signal), job).catch(() => {});
  const chat = box.spawn(['ai', 'chat', count(2000), '--model', MODEL]);
  await waitFor('tokens', () => tokens(job.text) > 20, 60000);
  await waitFor('both to count as work', () => /2 running/.test(JSON.stringify(box.update().restart_blocked_by)), 20000);
  abort.abort();
  chat.child.kill('SIGKILL');
  await Promise.all([reading, chat.done]);
  const left = Date.now();
  const released = await waitFor('the abandoned work to end', () => !/running/.test(JSON.stringify(box.update().restart_blocked_by)) && Date.now(), 620000);
  log(`gone: clients killed mid-answer; their work was gone after ${((released - left) / 1000).toFixed(0)} s`);
  await box.restarted(200000);
  log(`gone: restarted ${((Date.now() - left) / 1000).toFixed(0)} s after the clients went away`);
  box.stop();
}

log(`v${versionOf(old)} -> v${target}, no network except this script`);
if (!process.argv.includes('--abandoned-only')) await duringInference();
await abandoned();
const foreign = requests.filter(r => !r.startsWith('api.github.com/repos/tik-choco/mistl/') && !r.startsWith('github.com/tik-choco/mistl/'));
assert.deepEqual(foreign, []);
log(`requests served: ${[...new Set(requests)].join(', ')}`);
console.log('\nPASS');
process.exit(0);
