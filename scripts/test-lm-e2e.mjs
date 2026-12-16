// Live `mistl lm` check in an empty home: nothing but the mistl binary is
// provided, so it must fetch, verify and run the engine and the model itself.
// Linux. Needs network access unless --cache points at a filled cache.
//   node scripts/test-lm-e2e.mjs [--bin PATH] [--cache DIR] [--log FILE]
// --cache keeps DIR (it is created and filled when empty); without it a
// temporary cache is used and removed. The mistl daemon runs in an isolated
// state directory, and external connections stay OFF.
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { appendFileSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, renameSync, rmSync, statSync, truncateSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';

const opt = name => { const i = process.argv.indexOf(name); return i < 0 ? null : process.argv[i + 1]; };
const bin = path.resolve(opt('--bin') || 'target/debug/mistl');
const logFile = opt('--log') && path.resolve(opt('--log'));
const root = mkdtempSync(path.join(tmpdir(), 'mistl-lm-e2e-'));
const cache = path.resolve(opt('--cache') || path.join(root, 'cache'));
const home = path.join(root, 'home');
mkdirSync(home);
// No PATH: an installed ollama, python or docker cannot help.
const env = { HOME: home, MISTLM_CACHE_DIR: cache, PATH: '/nonexistent' };
const global = ['--instance', 'lm-e2e', '--state-dir', path.join(root, 'state'), '--no-tray'];
const sleep = ms => new Promise(r => setTimeout(r, ms));
const scrub = text => text.replaceAll(cache, '<cache>').replaceAll(root, '<tmp>');
const log = msg => { console.log(msg); if (logFile) appendFileSync(logFile, `${msg}\n`); };
if (logFile) writeFileSync(logFile, '');

function mistl(args, { extra = {}, input = '', timeout = 1800000 } = {}) {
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

try {
  log(`mistl ${spawnSync(bin, ['--version'], { encoding: 'utf8' }).stdout.trim()}, ${process.platform}-${process.arch}`);
  if (!existsSync(path.join(cache, 'models', 'qwen3-0.6b', 'verified.json'))) {
    step('nothing installed');
    fails(['lm', '--offline', 'run', 'qwen3', 'hi'], /Run `mistl lm pull qwen3:0\.6b` online/);
    ok(['lm', 'doctor']);
    await killedDownload();
  }

  step('one command: fetch, verify, chat');
  assert.match(ok([...ask, '--verbose']).stdout, /43/);

  step('offline reuse, with every proxy dead');
  assert.match(ok(['lm', '--offline', ...ask.slice(1), '--verbose'], { extra: deadProxy }).stdout, /43/);
  assert.match(ok(ask, { extra: deadProxy }).stdout, /43/);
  ok(['lm', '--offline', 'run', 'qwen3'], { input: 'Say hello.' });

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
  ok(['lm', 'stop']);
  assert.equal(JSON.parse(ok(['ai', 'external', 'get']).stdout).registrations.length, 0);

  step('Ctrl-C during an answer');
  const child = spawn(bin, [...global, 'lm', 'run', 'qwen3', 'Write a very long story about the sea.'], { env, stdio: ['ignore', 'pipe', 'inherit'] });
  await new Promise(r => child.stdout.once('data', r));
  child.kill('SIGINT');
  assert.equal(await new Promise(r => child.once('exit', r)), 1);
  assert(!engineRunning());

  if (!opt('--cache')) {
    step('rm');
    ok(['lm', 'rm', 'qwen3', '--engine']);
    ok(['lm', 'ls']);
  }
  log('\nPASS');
} finally {
  spawnSync(bin, [...global, 'lm', 'stop'], { env });
  spawnSync(bin, [...global, 'daemon', 'stop'], { env });
  rmSync(root, { recursive: true, force: true });
}
