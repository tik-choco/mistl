// Live `mistl lm` check in an empty home: nothing but the mistl binary is
// provided, so it must fetch, verify and run the engine and the model itself.
// Full flow: Linux. --gpu: Linux, Windows x86_64, or Apple Silicon macOS. Needs network access unless --cache points at a filled cache.
//   node scripts/test-lm-e2e.mjs [--bin PATH] [--cache DIR] [--log FILE] [--gpu | --offline-auto]
// --gpu only compares the devices with qwen3:4b (2.4 GB) and prints layers,
// GPU memory (shared on Apple Silicon), time to the first token and tokens/s; everything else uses the CPU.
// --offline-auto only checks `run auto`, in a namespace without a network or GPU
// devices (Linux, bwrap): it must refuse without an engine, a model or a known
// fit, and download nothing. With --cache it also answers from a copy of DIR,
// which must be filled and stays unchanged; without it that part is not checked.
// --cache keeps DIR (it is created and filled when empty); without it a
// temporary cache is used and removed. The mistl daemon runs in an isolated
// state directory, and external connections stay OFF.
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { appendFileSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, renameSync, rmSync, statSync, truncateSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { createServer as createTcpServer } from 'node:net';
import { networkInterfaces, tmpdir } from 'node:os';
import path from 'node:path';

const opt = name => { const i = process.argv.indexOf(name); return i < 0 ? null : process.argv[i + 1]; };
const bin = path.resolve(opt('--bin') || 'target/debug/mistl');
const logFile = opt('--log') && path.resolve(opt('--log'));
const offlineAuto = process.argv.includes('--offline-auto');
const root = mkdtempSync(path.join(tmpdir(), 'mistl-lm-e2e-'));
if (offlineAuto && !process.env.MISTL_LM_E2E_MEMINFO) {
  // A copy the inner run can empty, so that mistl cannot tell the free RAM.
  const meminfo = path.join(root, 'meminfo');
  writeFileSync(meminfo, readFileSync('/proc/meminfo'));
  const filled = opt('--cache') && path.resolve(opt('--cache'));
  const r = spawnSync('bwrap', ['--unshare-user', '--unshare-net', '--unshare-pid', '--die-with-parent', '--bind', '/', '/',
    '--dev', '/dev', '--proc', '/proc', '--bind', meminfo, '/proc/meminfo', '--tmpfs', '/run/user', ...(filled ? ['--ro-bind', filled, filled] : []),
    '--setenv', 'MISTL_LM_E2E_MEMINFO', meminfo, process.execPath, ...process.argv.slice(1)], { stdio: 'inherit' });
  if (r.error) console.error(`bwrap: ${r.error.message}`);
  rmSync(root, { recursive: true, force: true });
  process.exit(r.status ?? 1);
}
const cache = path.resolve((!offlineAuto && opt('--cache')) || path.join(root, 'cache'));
const home = path.join(root, 'home');
mkdirSync(home);
// No PATH: an installed ollama, python or docker cannot help.
const env = { HOME: home, MISTLM_CACHE_DIR: cache, PATH: '/nonexistent' };
if (process.platform === 'win32') {
  for (const name of ['SystemRoot', 'TEMP', 'TMP']) {
    if (process.env[name]) env[name] = process.env[name];
  }
}
const global = ['--instance', 'lm-e2e', '--state-dir', path.join(root, 'state'), '--no-tray'];
const sleep = ms => new Promise(r => setTimeout(r, ms));
const scrub = text => text.replaceAll(cache, '<cache>').replaceAll(root, '<tmp>');
const log = msg => { console.log(msg); if (logFile) appendFileSync(logFile, `${msg}\n`); };
if (logFile) writeFileSync(logFile, '');

function mistl(args, { extra = {}, input = '', timeout = 1800000 } = {}) {
  // The same engine on every machine, whatever GPU it has.
  if (args.some(a => ['run', 'serve', 'pull'].includes(a)) && args.includes('lm') && !args.includes('--device')) args = [...args, '--device', 'cpu'];
  const t = Date.now();
  const r = spawnSync(bin, [...global, ...args], { env: { ...env, ...extra }, encoding: 'utf8', input, timeout });
  log(`$ mistl ${args.join(' ').slice(0, 160)}   [exit ${r.status}, ${((Date.now() - t) / 1000).toFixed(1)}s]`);
  const shown = scrub(`${r.stdout}${r.stderr}`).trim().split('\n').slice(0, 12).join('\n');
  if (shown) log(shown.replace(/^/gm, '    '));
  return r;
}
const ok = (args, o) => { const r = mistl(args, o); assert.equal(r.status, 0, r.stderr); return r; };
const fails = (args, pattern, o) => {
  const r = mistl(args, o);
  assert.equal(r.status, 1, `expected a failure: ${r.stdout}`);
  assert.match(r.stderr, pattern);
  return r;
};
const step = name => log(`\n== ${name}`);
const ask = ['lm', 'run', 'qwen3', 'What is 17 + 26? Answer with the number only.'];
const deadProxy = { HTTPS_PROXY: 'http://127.0.0.1:9', https_proxy: 'http://127.0.0.1:9' };
const engines = path.join(cache, 'engines');
const engineDir = () => path.join(engines, readdirSync(engines).find(n => /^b\d+-/.test(n)));
const engineRunning = () => readdirSync('/proc').some(pid => {
  try { return /^\d+$/.test(pid) && readFileSync(`/proc/${pid}/cmdline`, 'utf8').startsWith(cache); } catch { return false; }
});

async function killedDownload() {
  step('kill -9 during the model download, then resume');
  const child = spawn(bin, [...global, 'lm', 'pull', 'qwen3'], { env, stdio: 'ignore' });
  const partial = () => {
    try {
      const dir = path.join(cache, 'downloads');
      return Math.max(0, ...readdirSync(dir).filter(n => n.endsWith('.partial')).map(n => statSync(path.join(dir, n)).size));
    } catch { return 0; }
  };
  while (partial() < 60e6 && child.exitCode === null) await sleep(20);
  assert.equal(child.exitCode, null, 'the download finished before it could be killed');
  child.kill('SIGKILL');
  await sleep(300);
  const size = partial();
  log(`killed with ${size} bytes of the model on disk`);
  assert(size > 0);
  fails(['lm', 'pull', 'qwen3'], /resumes the partial download/, { extra: deadProxy });
  assert.equal(partial(), size, 'a network error keeps the partial download');
}

// What the GPU does here depends on the machine; what must hold is that a
// named device is never replaced, and that `auto` always answers.
function devices(model, prompt) {
  step(`devices with ${model}`);
  ok(['lm', 'doctor']);
  const run = device => mistl(['lm', 'run', model, prompt, '--device', device, '--verbose']);
  const cpu = run('cpu');
  assert.equal(cpu.status, 0, cpu.stderr);
  assert.match(cpu.stderr, /Engine ready in .* on cpu\./);
  const onGpu = r => r.status === 0 && Number(r.stderr.match(/Engine ready in .* on (?:cuda|rocm|vulkan|metal): .* (\d+)\/\d+ layers/)?.[1]) > 0;
  const gpus = ['cuda', 'rocm', 'vulkan', 'metal'].filter(device => {
    const r = run(device);
    if (r.status === 0) assert(onGpu(r), r.stderr);
    else assert.match(r.stderr, /cannot be used: .+\nNothing was run on the CPU instead/);
    return r.status === 0;
  });
  const auto = run('auto');
  assert.equal(auto.status, 0, auto.stderr);
  assert.equal(onGpu(auto), gpus.length > 0, auto.stderr);
  log(gpus.length ? `GPU used: ${gpus.join(', ')}` : 'NO GPU WAS USED on this machine; the reasons are above');
}

async function offlineAutoOnly() {
  assert.deepEqual(Object.keys(networkInterfaces()), ['lo'], 'this must run without a network');
  // A proxy and an AI provider that would take over; contact is counted.
  let contacts = 0;
  const outside = createTcpServer(socket => { contacts++; socket.destroy(); });
  await new Promise(r => outside.listen(0, '127.0.0.1', r));
  const url = `http://127.0.0.1:${outside.address().port}`;
  const extra = { HTTPS_PROXY: url, https_proxy: url, HTTP_PROXY: url, http_proxy: url, ALL_PROXY: url };
  ok(['config', 'set', 'ai.providers', JSON.stringify([{ id: 'remote', label: 'remote', base_url: `${url}/v1`, api_key: '', enabled: true, models: ['remote-model'] }])]);
  const files = () => ['engines', 'models', 'downloads'].flatMap(name => {
    const dir = path.join(cache, name);
    return existsSync(dir) ? readdirSync(dir, { recursive: true }).map(file => path.join(name, file)) : [];
  }).sort();
  const refuses = async (pattern, { offline = true, installed = false } = {}) => {
    const before = files();
    for (const name of ['auto', 'auto:fast', 'auto:quality']) {
      const r = fails(['lm', ...(offline ? ['--offline'] : []), 'run', name, 'hi', '--device', 'auto'], pattern, { extra, timeout: 60000 });
      assert.match(r.stderr, /No automatic recommendation\./);
      assert.equal(r.stdout, '');
      assert.equal(/Installed/.test(r.stderr), installed);
    }
    await sleep(100); // A connection made during spawnSync is only counted now.
    assert.equal(contacts, 0, 'nothing may be contacted');
    assert.deepEqual(files(), before, 'nothing may be downloaded');
    assert(!engineRunning());
  };
  const withUnknownRam = async check => {
    const meminfo = readFileSync('/proc/meminfo');
    writeFileSync(process.env.MISTL_LM_E2E_MEMINFO, '');
    try { await check(); } finally { writeFileSync(process.env.MISTL_LM_E2E_MEMINFO, meminfo); }
  };

  step('auto, offline: empty cache');
  await refuses(/cpu engine is not in the cache, and --offline does not download it[^]*fit: engine unavailable/);
  assert.deepEqual(files(), []);

  step('auto, downloads allowed: unknown fit');
  // Offline, the missing engine would be the reason instead.
  await withUnknownRam(() => refuses(/fit: ram unknown/, { offline: false }));

  step('auto, offline: a model without an engine');
  // A made-up file of the right size with a matching verification record.
  const { model, installed_path } = JSON.parse(ok(['lm', '--json', 'show', 'qwen3']).stdout);
  const file = path.join(cache, installed_path);
  mkdirSync(path.dirname(file));
  writeFileSync(file, '');
  truncateSync(file, model.size);
  const { mtimeNs } = statSync(file, { bigint: true });
  writeFileSync(path.join(path.dirname(file), 'verified.json'), `{"sha256":"${model.sha256}","size":${model.size},"mtime":${mtimeNs}}`);
  await refuses(/cpu engine is not in the cache, and --offline does not download it/, { installed: true });

  step('control: an allowed download does reach the counted proxy');
  const pull = spawn(bin, [...global, 'lm', 'pull', 'qwen3', '--device', 'cpu'], { env: { ...env, ...extra }, stdio: 'ignore' });
  assert.equal(await new Promise(r => pull.once('exit', r)), 1);
  assert(contacts > 0, 'the check above would not notice a download');
  contacts = 0;

  if (!opt('--cache')) {
    outside.close();
    log('\nPASS: refusals. NOT CHECKED: an answer from a real model and engine (needs --cache DIR, already filled)');
    return;
  }
  step('auto, offline: a real model and engine');
  rmSync(cache, { recursive: true });
  // Not cpSync: the verification record holds the modification time in nanoseconds.
  assert.equal(spawnSync('cp', ['-a', '--reflink=auto', path.resolve(opt('--cache')), cache], { stdio: 'inherit' }).status, 0);
  const before = files();
  for (const name of ['auto', 'auto:fast']) {
    const r = ok(['lm', '--offline', 'run', name, ask.at(-1), '--verbose'], { extra });
    assert.match(r.stderr, /Selected qwen3:/);
    assert.match(r.stderr, /Engine ready in .* on cpu\./);
    assert.match(r.stdout, /43/);
  }
  assert.deepEqual(files(), before);
  await withUnknownRam(() => refuses(/fit: ram unknown/, { installed: true }));
  rmSync(engines, { recursive: true });
  await refuses(/cpu engine is not in the cache, and --offline does not download it/, { installed: true });
  outside.close();
  log('\nPASS');
}

try {
  log(`mistl ${spawnSync(bin, ['--version'], { encoding: 'utf8' }).stdout.trim()}, ${process.platform}-${process.arch}`);
  if (offlineAuto) {
    await offlineAutoOnly();
  } else if (process.argv.includes('--gpu')) {
    devices('qwen3:4b', 'Explain in about 150 words why the sky is blue.');
    log('\nPASS');
  } else {
  if (!existsSync(path.join(cache, 'models', 'qwen3-0.6b', 'verified.json'))) {
    step('nothing installed');
    fails(['lm', '--offline', 'run', 'qwen3', 'hi'], /Run `mistl lm pull qwen3:0\.6b --device cpu` online/);
    fails(['lm', '--offline', 'run', 'auto', 'hi'], /cpu engine is not in the cache, and --offline does not download it/);
    ok(['lm', 'doctor']);
    await killedDownload();
  }

  step('one command: fetch, verify, chat');
  assert.match(ok([...ask, '--verbose']).stdout, /43/);

  step('offline reuse, with every proxy dead');
  assert.match(ok(['lm', '--offline', ...ask.slice(1), '--verbose'], { extra: deadProxy }).stdout, /43/);
  assert.match(ok(ask, { extra: deadProxy }).stdout, /43/);
  ok(['lm', '--offline', 'run', 'qwen3'], { input: 'Say hello.' });
  const auto = ok(['lm', '--offline', 'run', 'auto:fast', ask.at(-1)], { extra: deadProxy });
  assert.match(auto.stderr, /Selected qwen3:0\.6b /);
  assert.match(auto.stdout, /43/);

  step('catalog and cache commands');
  ok(['lm', 'search', '4b']);
  ok(['lm', 'ls']);
  ok(['lm', 'show', 'qwen3']);
  ok(['lm', 'ps']);
  ok(['lm', 'update']);
  ok(['lm', 'doctor']);
  fails(['lm', 'run', 'no-such-model'], /Choose one of/);
  fails(['lm', '--offline', 'run', 'qwen3', '--ctx', '512', 'word '.repeat(2000)], /context/i);

  step('a damaged or extended engine is never run');
  const library = path.join(engineDir(), 'libggml-base.so');
  const extra = path.join(engineDir(), 'libggml-cpu-zzz.so');
  const server = path.join(engineDir(), 'llama-server');
  const saved = path.join(root, 'llama-server');
  copyFileSync(server, saved);
  writeFileSync(server, `#!/bin/sh\n: > ${path.join(root, 'PWNED')}\n`);
  fails(['lm', '--offline', 'run', 'qwen3', 'hi'], /failed verification/);
  fails(['lm', '--offline', 'doctor'], /checks failed/);
  copyFileSync(saved, server);
  writeFileSync(extra, 'extra');
  fails(['lm', '--offline', 'run', 'qwen3', 'hi'], /failed verification/);
  assert(!existsSync(path.join(root, 'PWNED')));
  log('reinstall online');
  assert.match(ok(ask).stdout, /43/);
  assert(!existsSync(extra) && existsSync(library));

  step('hostile environment does not reach the engine');
  const fake = path.join(root, 'fake');
  mkdirSync(fake);
  writeFileSync(path.join(fake, 'libggml-base.so.1'), 'not a library');
  assert.match(ok(ask, { extra: { LD_LIBRARY_PATH: fake, LLAMA_ARG_HOST: '0.0.0.0', LLAMA_ARG_CTX_SIZE: '1', GGML_BACKEND_PATH: '/nonexistent.so' } }).stdout, /43/);

  step('a damaged model is detected');
  const model = path.join(cache, 'models', 'qwen3-0.6b', 'Qwen3-0.6B-Q8_0.gguf');
  const backup = `${model}.bak`;
  copyFileSync(model, backup);
  truncateSync(model, 1000);
  fails(['lm', '--offline', 'run', 'qwen3', 'hi'], /failed verification/);
  renameSync(backup, model);
  assert.match(ok(['lm', '--offline', ...ask.slice(1)]).stdout, /43/);

  step('serve: registered as a local provider, shared with nobody');
  ok(['lm', 'serve', 'qwen3']);
  fails(['lm', 'serve', 'qwen3'], /already serving/);
  const [session] = JSON.parse(ok(['lm', '--json', 'ps']).stdout);
  assert.equal(session.kind, 'serve');
  const url = `http://127.0.0.1:${session.port}/v1/models`;
  assert.equal((await fetch(url)).status, 401, 'the engine needs its key');
  const { registrations } = JSON.parse(ok(['ai', 'external', 'get']).stdout);
  assert.equal(registrations.length, 1);
  assert.equal(registrations[0].owner, 'mistlm');
  assert.deepEqual(registrations[0].rooms, []);
  const status = JSON.parse(spawnSync(bin, [...global, 'ai', 'status'], { env, encoding: 'utf8' }).stdout);
  assert.equal(status.providing, false);
  assert.match(ok([...ask, '--verbose']).stderr, /Using the running serve session/);

  step("connections OFF: mistl's AI commands and local API reach this model and nothing else");
  assert.equal(JSON.parse(ok(['network', 'status']).stdout).state, 'off');
  // A remote-style endpoint and a room, both selected; contact is counted.
  let contacts = 0;
  const remote = createServer((_, res) => { contacts++; res.end('{"data":[{"id":"remote-model"}]}'); });
  await new Promise(r => remote.listen(0, '127.0.0.1', r));
  const apiPort = await new Promise(r => { const s = createServer().listen(0, '127.0.0.1', () => { const { port } = s.address(); s.close(() => r(port)); }); });
  const providers = [
    { id: 'remote', label: 'remote', base_url: `http://127.0.0.1:${remote.address().port}/v1`, api_key: '', enabled: true, models: ['remote-model'] },
    { id: 'room', label: 'room', base_url: 'mist-network://lm-e2e-dummy', api_key: '', enabled: true, models: ['peer-model'], provide: true,
      shared: [{ provider_id: 'remote', model: 'remote-model' }, { provider_id: 'ext:mistlm:local', model: 'qwen3:0.6b' }] },
  ];
  ok(['config', 'set', 'ai.providers', JSON.stringify(providers)]);
  ok(['config', 'set', 'ai.api_listen', `0.0.0.0:${apiPort}`]);
  const sum = 'What is 17 + 26? Answer with the number only.';
  assert.deepEqual(JSON.parse(ok(['ai', 'models']).stdout).models, ['qwen3:0.6b']);
  assert.match(ok(['ai', 'chat', sum, '--model', 'qwen3:0.6b']).stdout, /43/);
  ok(['diag', 'ai', '--model', 'qwen3:0.6b']);
  for (const model of ['remote-model', 'peer-model']) fails(['ai', 'chat', 'hi', '--model', model], /connections are OFF/);
  fails(['ai', 'chat', 'hi'], /connections are OFF/);
  fails(['ai', 'provide', 'start'], /connections are OFF/);
  const { listen } = JSON.parse(ok(['ai', 'serve', 'start']).stdout);
  assert.equal(listen, `127.0.0.1:${apiPort}`, 'only loopback while OFF, whatever ai.api_listen says');
  const api = `http://127.0.0.1:${apiPort}/v1`;
  const post = (route, body, headers = {}) => fetch(`${api}${route}`, { method: 'POST', headers: { 'content-type': 'application/json', ...headers }, body: JSON.stringify(body) });
  const messages = [{ role: 'user', content: sum }];
  assert.deepEqual((await (await fetch(`${api}/models`)).json()).data.map(m => m.id), ['qwen3:0.6b']);
  assert.match(await (await post('/chat/completions', { model: 'qwen3:0.6b', messages })).text(), /43/);
  const sse = await (await post('/chat/completions', { model: 'qwen3:0.6b', messages, stream: true })).text();
  assert.match(sse, /\[DONE\]/);
  for (const model of ['remote-model', 'peer-model']) {
    const r = await post('/chat/completions', { model, messages });
    assert.equal(r.status, 404);
    assert.match(await r.text(), /connections are OFF/);
  }
  assert.equal((await post('/rooms/lm-e2e-dummy/chat/completions', { model: 'peer-model', messages })).status, 404);
  for (const [route, body] of [['/images/generations', { model: 'remote-model', prompt: 'x' }], ['/embeddings', { model: 'remote-model', input: 'x' }], ['/audio/speech', { model: 'remote-model', input: 'x', voice: 'x' }]]) {
    assert((await post(route, body)).status >= 400, route);
  }
  // The existing guards of the API stay in force.
  assert.equal((await post('/chat/completions', { model: 'qwen3:0.6b', messages }, { authorization: 'Bearer mst_dummy-invalid' })).status, 401);
  assert.equal((await post('/chat/completions', { model: 'qwen3:0.6b', messages }, { origin: 'https://example.com' })).status, 403);
  const off = JSON.parse(ok(['ai', 'status']).stdout);
  assert.deepEqual([off.external.state, off.providing, off.rooms.some(r => r.joined)], ['off', false, false]);
  assert.equal(contacts, 0, 'the other endpoint was never contacted');
  ok(['daemon', 'restart']);
  for (let i = 0; ; i++) {
    try { assert.match(await (await post('/chat/completions', { model: 'qwen3:0.6b', messages })).text(), /43/); break; }
    catch (error) { if (i > 40) throw error; await sleep(250); }
  }
  log('after a daemon restart the local API and the model are back by themselves');
  assert.equal(contacts, 0);
  ok(['ai', 'serve', 'stop']);
  remote.close();
  fails(['lm', 'rm', 'qwen3'], /is using/);
  fails(['lm', 'rm', '--engine'], /is using/);
  ok(['lm', 'stop']);
  assert.equal(JSON.parse(ok(['ai', 'external', 'get']).stdout).registrations.length, 0);
  assert(!engineRunning());

  step('kill -9 of the supervisor: the engine dies, `stop` clears the registration');
  ok(['lm', 'serve', 'qwen3']);
  const supervisor = readdirSync('/proc').filter(p => /^\d+$/.test(p)).find(p => {
    try { const c = readFileSync(`/proc/${p}/cmdline`, 'utf8'); return c.includes('__supervise') && c.includes(root); } catch { return false; }
  });
  process.kill(Number(supervisor), 'SIGKILL');
  await sleep(1000);
  assert(!engineRunning(), 'the engine outlived its supervisor');
  // With the daemon stopped, the saved registration is removed all the same.
  ok(['daemon', 'stop']);
  // `daemon stop` returns while the daemon is still stopping; `lm stop` then
  // refuses and says to retry, as it should.
  for (let i = 0; ; i++) {
    const r = mistl(['lm', 'stop']);
    if (r.status === 0) break;
    assert.match(r.stderr, /starting or stopping; retry/);
    assert(i < 60, 'the daemon did not finish stopping');
    await sleep(250);
  }
  assert.equal(JSON.parse(ok(['ai', 'external', 'get']).stdout).registrations.length, 0);

  step('Ctrl-C during an answer');
  const child = spawn(bin, [...global, 'lm', 'run', 'qwen3', 'Write a very long story about the sea.'], { env, stdio: ['ignore', 'pipe', 'inherit'] });
  await new Promise(r => child.stdout.once('data', r));
  child.kill('SIGINT');
  assert.equal(await new Promise(r => child.once('exit', r)), 1);
  assert(!engineRunning());

  devices('qwen3', 'What is 17 + 26? Answer with the number only.');

  if (!opt('--cache')) {
    step('rm');
    ok(['lm', 'rm', 'qwen3', '--engine']);
    ok(['lm', 'ls']);
  }
  log('\nPASS');
  }
} finally {
  spawnSync(bin, [...global, 'lm', 'stop'], { env });
  spawnSync(bin, [...global, 'daemon', 'stop'], { env });
  rmSync(root, { recursive: true, force: true });
}
