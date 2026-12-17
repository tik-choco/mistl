#!/usr/bin/env node
// Drives scripts/bench-lm-ollama.mjs for a paired CPU run of MISTL LM and
// Ollama on one Linux host, in a throwaway directory. See docs/lm-benchmark.md.
//
//   node scripts/run-lm-ollama-cpu.mjs --mistl target/release/mistl --work DIR \
//     [--ollama /usr/local/bin/ollama] [--cpus 0-7] [--threads 8] [--context 4096] \
//     [--pairs 4] [--rounds 5] [--cold 5] [--direct 2] [--max-tokens 320]
//
// DIR gets an empty HOME, its own MISTLM_CACHE_DIR, mistl state and
// OLLAMA_MODELS. It needs the model in DIR/cache already
// (`mistl lm pull qwen3:0.6b --device cpu` with MISTLM_CACHE_DIR=DIR/cache).
// Only one engine runs at a time; both are pinned to --cpus with taskset.
// Ports 21611-21614 on 127.0.0.1 must be free; the client runs on CPUs 8-15.
import { spawn, spawnSync } from 'node:child_process';
import { mkdirSync, writeFileSync, openSync } from 'node:fs';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import { parseArgs } from 'node:util';
import { loadavg } from 'node:os';
import { completion } from './bench-lm-ollama.mjs';

const { values: v } = parseArgs({ options: Object.fromEntries(
  ['mistl', 'ollama', 'work', 'cpus', 'threads', 'context', 'pairs', 'rounds', 'cold', 'direct', 'max-tokens']
    .map(k => [k, { type: 'string' }])) });
if (!v.mistl || !v.work) throw new Error('Usage: see the header of scripts/run-lm-ollama-cpu.mjs.');
const bin = path.resolve(v.mistl), ollamaBin = v.ollama ?? '/usr/local/bin/ollama';
const work = path.resolve(v.work), cpus = v.cpus ?? '0-7';
const threads = v.threads ?? '8', context = v.context ?? '4096', maxTokens = v['max-tokens'] ?? '320';
const pairs = Number(v.pairs ?? 4), rounds = v.rounds ?? '5', coldRuns = Number(v.cold ?? 5), directPairs = Number(v.direct ?? 2);
const model = 'qwen3:0.6b', imported = 'bench:imported';
const gguf = path.join(work, 'cache/models/qwen3-0.6b/Qwen3-0.6B-Q8_0.gguf');
const out = path.join(work, 'results');
mkdirSync(out, { recursive: true });
mkdirSync(path.join(work, 'home'), { recursive: true });
const env = { HOME: path.join(work, 'home'), PATH: '/usr/bin:/bin' };
const menv = { ...env, MISTLM_CACHE_DIR: path.join(work, 'cache') };
const oenv = { ...env, OLLAMA_HOST: '127.0.0.1:21611', OLLAMA_MODELS: path.join(work, 'ollama'),
  OLLAMA_NUM_PARALLEL: '1', OLLAMA_MAX_LOADED_MODELS: '1', OLLAMA_LLM_LIBRARY: 'cpu', OLLAMA_NOPRUNE: '1',
  CUDA_VISIBLE_DEVICES: '', HIP_VISIBLE_DEVICES: '', ROCR_VISIBLE_DEVICES: '', GGML_VK_VISIBLE_DEVICES: '' };
const sleep = ms => new Promise(r => setTimeout(r, ms));
const log = m => console.error(`[${new Date().toISOString()}] ${m}`);
const urls = { mistl: 'http://127.0.0.1:21612/v1', ollama: 'http://127.0.0.1:21611/v1' };
const names = { mistl: model, ollama: imported };
const prompt = 'Reference cold. Explain how a bicycle stays balanced while moving. Write a clear 300-word explanation for a beginner, using examples. Answer the question directly without mentioning the reference.';

function mistl(...args) {
  const r = spawnSync('taskset', ['-c', cpus, bin, '--instance', 'bench', '--state-dir', path.join(work, 'state'), '--no-tray', ...args],
    { env: menv, encoding: 'utf8', timeout: 300_000 });
  if (r.status !== 0) throw new Error(`mistl ${args.join(' ')}: ${r.stderr}`);
  return r.stdout;
}
async function until(url) {
  for (let i = 0; i < 300; i++) {
    try { if ((await fetch(url)).ok) return; } catch {}
    await sleep(100);
  }
  throw new Error(`${url} did not answer`);
}

let ollamaChild = null;
async function startOllama() {
  const logFd = openSync(path.join(work, 'ollama.log'), 'a');
  ollamaChild = spawn('taskset', ['-c', cpus, ollamaBin, 'serve'], { env: oenv, stdio: ['ignore', logFd, logFd] });
  await until('http://127.0.0.1:21611/api/version');
}
async function stopOllama() {
  if (!ollamaChild) return;
  const exited = new Promise(r => ollamaChild.once('exit', r));
  ollamaChild.kill('SIGTERM');
  await exited;
  ollamaChild = null;
  await sleep(1000);
}
async function startMistlFront() {
  mistl('network', 'off');
  mistl('config', 'set', 'ai.api_listen', '127.0.0.1:21612');
  mistl('ai', 'serve', 'start');
}
const lmServe = () => mistl('lm', '--offline', 'serve', model, '--ctx', context, '--threads', threads, '--device', 'cpu');
async function stopMistl() {
  for (const a of [['ai', 'serve', 'stop'], ['lm', 'stop'], ['daemon', 'stop']]) { try { mistl(...a); } catch {} }
  await sleep(1000);
}
const versions = {
  mistl: mistl('--version').trim(),
  ollama: spawnSync(ollamaBin, ['--version'], { encoding: 'utf8' }).stdout.trim().replace(/^ollama version is /, ''),
};

// Import the very file MISTL uses. Ollama copies it into a blob with the same hash.
writeFileSync(path.join(work, 'Modelfile'), [`FROM ${gguf}`, `PARAMETER num_ctx ${context}`,
  `PARAMETER num_thread ${threads}`, 'PARAMETER num_batch 2048', 'PARAMETER use_mmap true', ''].join('\n'));
await startOllama();
const created = spawnSync(ollamaBin, ['create', imported, '-f', path.join(work, 'Modelfile')], { env: oenv, encoding: 'utf8' });
if (created.status !== 0) throw new Error(created.stderr);
await stopOllama();
const blob = path.join(work, 'ollama/blobs', `sha256-${spawnSync('sha256sum', [gguf], { encoding: 'utf8' }).stdout.split(' ')[0]}`);

function bench(engine, url, name, file, backend, environment) {
  // The client runs on other cores than the engine.
  const r = spawnSync('taskset', ['-c', '8-15', process.execPath, path.join(import.meta.dirname, 'bench-lm-ollama.mjs'), 'capture',
    '--engine', engine, '--url', url, '--model', name, '--gguf', file,
    '--context', context, '--threads', threads, '--device', 'cpu', '--backend', backend,
    '--environment', environment, '--version', versions[engine], '--rounds', rounds, '--concurrency', '1',
    '--max-tokens', maxTokens], { encoding: 'utf8', timeout: 1_800_000 });
  if (r.status !== 0) throw new Error(`${engine} capture: ${r.stderr}`);
  return r.stdout;
}
function compareFiles(mistlFile, ollamaFile) {
  const cmp = spawnSync(process.execPath, [path.join(import.meta.dirname, 'bench-lm-ollama.mjs'), 'compare', mistlFile, ollamaFile], { encoding: 'utf8' });
  if (cmp.status !== 0) throw new Error(cmp.stderr);
  return JSON.parse(cmp.stdout);
}
async function capture(engine, tag) {
  if (engine === 'ollama') await startOllama();
  else { await startMistlFront(); lmServe(); }
  let text;
  try {
    text = bench(engine, urls[engine], names[engine], engine === 'mistl' ? gguf : blob,
      engine === 'mistl' ? 'llama.cpp' : 'ollama-runner', `this-host-cpus-${cpus}`);
  } finally {
    if (engine === 'ollama') await stopOllama(); else await stopMistl();
  }
  const file = path.join(out, `${tag}-${engine}.json`);
  writeFileSync(file, text);
  return file;
}

const summary = { versions, cpus, threads, context, maxTokens, rounds, warm: [], cold: [] };
for (let i = 0; i < pairs; i++) {
  const order = i % 2 ? ['ollama', 'mistl'] : ['mistl', 'ollama'];
  const files = {};
  for (const engine of order) { log(`warm pair ${i} ${engine}`); files[engine] = await capture(engine, `warm${i}`); }
  const result = compareFiles(files.mistl, files.ollama);
  summary.warm.push({ pair: i, order, loadavg: loadavg(), result });
  writeFileSync(path.join(out, `warm${i}-compare.json`), JSON.stringify(result, null, 2));
}

// The two bundled llama-server binaries started directly with the same
// arguments, without mistl's API or Ollama's scheduler in front. This splits
// a difference between the engines from one in the layer in front of them.
const engines = { mistl: path.join(work, 'cache/engines/b13358-linux-x86_64/llama-server'),
  ollama: path.join(path.dirname(path.dirname(spawnSync('readlink', ['-f', ollamaBin], { encoding: 'utf8' }).stdout.trim())), 'lib/ollama/llama-server') };
async function direct(engine, tag) {
  const port = engine === 'mistl' ? '21613' : '21614';
  const child = spawn('taskset', ['-c', cpus, engines[engine], '-m', gguf, '--host', '127.0.0.1', '--port', port, '--offline',
    '-np', '1', '-c', context, '-a', model, '--chat-template-kwargs', '{"enable_thinking":false}', '-t', threads,
    '--device', 'none', '-ngl', '0'], { env: { PATH: '/usr/bin:/bin', LD_LIBRARY_PATH: path.dirname(engines[engine]) },
    stdio: ['ignore', openSync(path.join(out, `${tag}-${engine}.log`), 'w'), 'ignore'] });
  const exited = new Promise(r => child.once('exit', r));
  let text;
  try {
    await until(`http://127.0.0.1:${port}/health`);
    text = bench(engine, `http://127.0.0.1:${port}/v1`, model, gguf, `llama-server direct`, 'direct');
  } finally {
    child.kill('SIGTERM');
    await exited;
    await sleep(1000);
  }
  const file = path.join(out, `${tag}-${engine}.json`);
  writeFileSync(file, text);
  return file;
}
summary.direct = [];
for (let i = 0; i < directPairs; i++) {
  const order = i % 2 ? ['ollama', 'mistl'] : ['mistl', 'ollama'];
  const files = {};
  for (const engine of order) { log(`direct pair ${i} ${engine}`); files[engine] = await direct(engine, `direct${i}`); }
  const result = compareFiles(files.mistl, files.ollama);
  summary.direct.push({ pair: i, order, loadavg: loadavg(), result });
}

// "Cold" here: the API front end is up, the engine process is not running and
// the GGUF is in the OS page cache (dropping it needs root). Time from asking
// for the model to the first visible token, plus the steady request after it.
for (let i = 0; i < coldRuns; i++) {
  for (const engine of i % 2 ? ['ollama', 'mistl'] : ['mistl', 'ollama']) {
    log(`cold ${i} ${engine}`);
    let t0, serveMs = null, first;
    if (engine === 'ollama') {
      await startOllama();
      t0 = performance.now();
    } else {
      await startMistlFront();
      t0 = performance.now();
      lmServe();
      serveMs = performance.now() - t0;
    }
    first = await completion(urls[engine], names[engine], prompt, Number(maxTokens), 300_000);
    const second = await completion(urls[engine], names[engine], prompt, Number(maxTokens), 300_000);
    if (engine === 'ollama') await stopOllama(); else await stopMistl();
    summary.cold.push({ run: i, engine, loadavg: loadavg(), serveMs,
      coldTtftMs: first.ttftMs, startToFirstTokenMs: (serveMs ?? 0) + first.ttftMs,
      coldCompletionTokens: first.completionTokens, warmCachedPromptTokens: second.cachedPromptTokens, coldOutputSha256: first.outputSha256,
      warmTtftMs: second.ttftMs, warmOutputSha256: second.outputSha256 });
  }
}
writeFileSync(path.join(out, 'summary.json'), JSON.stringify(summary, null, 2));
console.log(JSON.stringify(summary, null, 2));
