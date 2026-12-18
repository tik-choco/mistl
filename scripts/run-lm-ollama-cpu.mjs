#!/usr/bin/env node
// Drives scripts/bench-lm-ollama.mjs for a paired CPU run of MISTL LM and
// Ollama on one Linux host, in a throwaway directory. See docs/lm-benchmark.md.
//
//   node scripts/run-lm-ollama-cpu.mjs --mistl target/release/mistl --work DIR \
//     [--ollama /usr/local/bin/ollama] [--layout pinned|split|none] [--cpus 0-7]
//     [--threads 8] [--context 4096] [--pairs 4] [--rounds 5] [--cold 5]
//     [--direct 2] [--phases 0] [--max-tokens 320] [--out NAME] [--model qwen3:0.6b]
//     [--concurrency 1] [--ollama-parallel 1] [--mistl-parallel N]
//
// DIR gets an empty HOME, its own MISTLM_CACHE_DIR, mistl state and
// OLLAMA_MODELS. It needs the model in DIR/cache already
// (`mistl lm pull qwen3:0.6b --device cpu` with MISTLM_CACHE_DIR=DIR/cache).
// Only one engine runs at a time. --layout:
//   pinned  every mistl process and Ollama on --cpus, the client on 8-15
//   split   as pinned, but the mistl daemon on 24-31 (Ollama cannot be split)
//   none    no taskset at all, as a user starts them
// --phases N adds N traced starts of `mistl lm serve` (needs strace): when
// the engine directory and model were checked, the supervisor and engine
// started, the engine listened, the supervisor saw it ready, and the first
// token arrived. Results go to DIR/NAME (default results). Ports 21611-21614
// on 127.0.0.1 must be free.
// --concurrency N adds N simultaneous requests per round after the single
// ones. mistl lm serves one request at a time (-np 1, its default), so those
// queue; --ollama-parallel sets OLLAMA_NUM_PARALLEL for the comparison. A
// capture that fails is recorded under `failed` and the run goes on.
// --mistl-parallel N starts `mistl lm serve --parallel N` (opt-in slots).
// Each capture also records the engine's peak RSS (VmHWM of llama-server).
// The GGUF is the one `mistl lm serve MODEL` itself loads (read from the
// engine's command line in a probe start), not the first file in the model
// directory. Ollama imports that file, and every capture, cold run and traced
// start checks the SHA-256 of what the running llama-server actually loaded
// (scripts/lm-loaded-model.mjs); a mismatch fails that capture instead of
// being compared.
import { spawn, spawnSync } from 'node:child_process';
import { mkdirSync, writeFileSync, openSync, readFileSync, readdirSync, existsSync, statSync } from 'node:fs';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import { parseArgs } from 'node:util';
import { loadavg } from 'node:os';
import { completion } from './bench-lm-ollama.mjs';
import { checkLoaded, engineProcesses, fileSha256, modelPaths } from './lm-loaded-model.mjs';

const { values: v } = parseArgs({ options: Object.fromEntries(
  ['mistl', 'ollama', 'work', 'layout', 'cpus', 'threads', 'context', 'pairs', 'rounds', 'cold', 'direct', 'phases', 'max-tokens', 'out', 'model', 'concurrency', 'ollama-parallel', 'mistl-parallel']
    .map(k => [k, { type: 'string' }])) });
if (!v.mistl || !v.work) throw new Error('Usage: see the header of scripts/run-lm-ollama-cpu.mjs.');
const bin = path.resolve(v.mistl), ollamaBin = v.ollama ?? '/usr/local/bin/ollama';
const work = path.resolve(v.work), cpus = v.cpus ?? '0-7', layout = v.layout ?? 'pinned';
if (!['pinned', 'split', 'none'].includes(layout)) throw new Error('--layout is pinned, split or none.');
const threads = v.threads ?? '8', context = v.context ?? '4096', maxTokens = v['max-tokens'] ?? '320';
const pairs = Number(v.pairs ?? 4), rounds = v.rounds ?? '5', coldRuns = Number(v.cold ?? 5);
const directPairs = Number(v.direct ?? 2), phaseRuns = Number(v.phases ?? 0);
const model = v.model ?? 'qwen3:0.6b', imported = 'bench:imported';
const concurrency = v.concurrency ?? '1', ollamaParallel = v['ollama-parallel'] ?? '1';
const mistlParallel = v['mistl-parallel'] ?? null;
const modelDir = path.join(work, 'cache/models', model.replace(':', '-'));
const ggufsInDir = readdirSync(modelDir).filter(f => f.endsWith('.gguf'));
const engineDir = path.join(work, 'cache/engines/b13358-linux-x86_64');
const out = path.join(work, v.out ?? 'results');
mkdirSync(out, { recursive: true });
mkdirSync(path.join(work, 'home'), { recursive: true });
const env = { HOME: path.join(work, 'home'), PATH: '/usr/bin:/bin' };
const menv = { ...env, MISTLM_CACHE_DIR: path.join(work, 'cache') };
const oenv = { ...env, OLLAMA_HOST: '127.0.0.1:21611', OLLAMA_MODELS: path.join(work, 'ollama'),
  OLLAMA_NUM_PARALLEL: ollamaParallel, OLLAMA_MAX_LOADED_MODELS: '1', OLLAMA_LLM_LIBRARY: 'cpu', OLLAMA_NOPRUNE: '1',
  CUDA_VISIBLE_DEVICES: '', HIP_VISIBLE_DEVICES: '', ROCR_VISIBLE_DEVICES: '', GGML_VK_VISIBLE_DEVICES: '' };
const sleep = ms => new Promise(r => setTimeout(r, ms));
const log = m => console.error(`[${new Date().toISOString()}] ${m}`);
const wall = () => performance.timeOrigin + performance.now();
const urls = { mistl: 'http://127.0.0.1:21612/v1', ollama: 'http://127.0.0.1:21611/v1' };
const names = { mistl: model, ollama: imported };
const prompt = 'Reference cold. Explain how a bicycle stays balanced while moving. Write a clear 300-word explanation for a beginner, using examples. Answer the question directly without mentioning the reference.';

// CPU set per role, or null for "not pinned".
const pinFor = role => layout === 'none' ? null :
  role === 'client' ? '8-15' : role === 'front' && layout === 'split' ? '24-31' : cpus;
const pinned = (role, argv) => pinFor(role) ? ['taskset', ['-c', pinFor(role), ...argv]] : [argv[0], argv.slice(1)];
const mistlArgs = args => [bin, '--instance', 'bench', '--state-dir', path.join(work, 'state'), '--no-tray', ...args];

function mistl(role, ...args) {
  const [cmd, argv] = pinned(role, mistlArgs(args));
  const r = spawnSync(cmd, argv, { env: menv, encoding: 'utf8', timeout: 300_000 });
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
  const [cmd, argv] = pinned('engine', [ollamaBin, 'serve']);
  ollamaChild = spawn(cmd, argv, { env: oenv, stdio: ['ignore', logFd, logFd] });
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
  mistl('front', 'network', 'off');
  mistl('front', 'config', 'set', 'ai.api_listen', '127.0.0.1:21612');
  mistl('front', 'ai', 'serve', 'start');
}
const serveArgs = ['lm', '--offline', 'serve', model, '--ctx', context, '--threads', threads, '--device', 'cpu',
  ...(mistlParallel ? ['--parallel', mistlParallel] : [])];
const lmServe = () => mistl('engine', ...serveArgs);
async function stopMistl() {
  for (const a of [['ai', 'serve', 'stop'], ['lm', 'stop'], ['daemon', 'stop']]) { try { mistl('front', ...a); } catch {} }
  await sleep(1000);
}
const versions = {
  mistl: mistl('front', '--version').trim(),
  ollama: spawnSync(ollamaBin, ['--version'], { encoding: 'utf8' }).stdout.trim().replace(/^ollama version is /, ''),
};

// Ask MISTL which file it loads for the model name: start it once and read
// the engine's model path. Picking a file from the directory could choose a
// different GGUF lying next to the real one.
await startMistlFront();
let probed;
try {
  lmServe();
  probed = [...new Set(engineProcesses(work).flatMap(p => modelPaths(p)))];
} finally { await stopMistl(); }
if (probed.length !== 1) throw new Error(`mistl lm serve ${model} loaded ${probed.length ? probed.join(', ') : 'no model file'}; expected exactly one GGUF.`);
const gguf = probed[0];
const ggufSha256 = await fileSha256(gguf);
if (ggufsInDir.length > 1) log(`${modelDir} holds ${ggufsInDir.join(', ')}; MISTL loads ${gguf}, so that file is benchmarked.`);

// Import the very file MISTL uses. Ollama copies it into a blob with the same hash.
writeFileSync(path.join(work, 'Modelfile'), [`FROM ${gguf}`, `PARAMETER num_ctx ${context}`,
  `PARAMETER num_thread ${threads}`, 'PARAMETER num_batch 2048', 'PARAMETER use_mmap true', ''].join('\n'));
await startOllama();
const created = spawnSync(ollamaBin, ['create', imported, '-f', path.join(work, 'Modelfile')], { env: oenv, encoding: 'utf8' });
if (created.status !== 0) throw new Error(created.stderr);
await stopOllama();
const blob = path.join(work, 'ollama/blobs', `sha256-${ggufSha256}`);
if (!existsSync(blob) || await fileSha256(blob) !== ggufSha256) throw new Error(`ollama create did not store ${gguf} as ${blob}.`);

// Context switches of the engine's threads. Involuntary ones mean the kernel
// took a CPU away from llama.cpp while it wanted to run.
const enginePids = () => engineProcesses(work).map(p => p.pid);
function switches() {
  let voluntary = 0, involuntary = 0;
  for (const pid of enginePids()) {
    for (const task of readdirSync(`/proc/${pid}/task`)) {
      try {
        const s = readFileSync(`/proc/${pid}/task/${task}/status`, 'utf8');
        voluntary += Number(/^voluntary_ctxt_switches:\s+(\d+)/m.exec(s)[1]);
        involuntary += Number(/^nonvoluntary_ctxt_switches:\s+(\d+)/m.exec(s)[1]);
      } catch {}
    }
  }
  return { voluntary, involuntary };
}

async function bench(engine, url, name, file, backend, environment) {
  const [cmd, argv] = pinned('client', [process.execPath, path.join(import.meta.dirname, 'bench-lm-ollama.mjs'), 'capture',
    '--engine', engine, '--url', url, '--model', name, '--gguf', file,
    '--context', context, '--threads', threads, '--device', 'cpu', '--backend', backend,
    '--environment', environment, '--version', versions[engine], '--rounds', rounds, '--concurrency', concurrency,
    '--max-tokens', maxTokens]);
  const before = switches();
  const r = spawnSync(cmd, argv, { encoding: 'utf8', timeout: 1_800_000 });
  const after = switches();
  const peakRssBytes = enginePids().reduce((sum, pid) => {
    try { return sum + Number(/^VmHWM:\s+(\d+) kB/m.exec(readFileSync(`/proc/${pid}/status`, 'utf8'))[1]) * 1024; } catch { return sum; }
  }, 0);
  if (r.status !== 0) throw new Error(`${engine} capture: ${r.stderr}`);
  const capture = JSON.parse(r.stdout);
  if (capture.ggufSha256 !== ggufSha256) throw new Error(`${engine} capture hashed ${file}, not the benchmark GGUF.`);
  // While the engine still runs: the file it really loaded, not the one we named.
  const loaded = await checkLoaded(work, ggufSha256, `${engine} capture`);
  capture.loadedSha256 = loaded.sha256;
  capture.loadedModelPaths = loaded.paths;
  capture.layout = layout;
  capture.enginePeakRssBytes = peakRssBytes;
  capture.slots = engine === 'mistl' ? Number(mistlParallel ?? 1) : Number(ollamaParallel);
  capture.engineContextSwitches = { voluntary: after.voluntary - before.voluntary, involuntary: after.involuntary - before.involuntary };
  return JSON.stringify(capture, null, 2);
}
function compareFiles(mistlFile, ollamaFile) {
  const cmp = spawnSync(process.execPath, [path.join(import.meta.dirname, 'bench-lm-ollama.mjs'), 'compare', mistlFile, ollamaFile], { encoding: 'utf8' });
  if (cmp.status !== 0) throw new Error(cmp.stderr);
  return JSON.parse(cmp.stdout);
}
const environment = `this-host-${layout}${layout === 'none' ? '' : `-cpus-${cpus}`}`;
async function capture(engine, tag) {
  if (engine === 'ollama') await startOllama();
  else { await startMistlFront(); lmServe(); }
  let text;
  try {
    text = await bench(engine, urls[engine], names[engine], engine === 'mistl' ? gguf : blob,
      engine === 'mistl' ? 'llama.cpp' : 'ollama-runner', environment);
  } finally {
    if (engine === 'ollama') await stopOllama(); else await stopMistl();
  }
  const file = path.join(out, `${tag}-${engine}.json`);
  writeFileSync(file, text);
  return file;
}

const summary = { versions, gguf, ggufSha256, layout, cpus: layout === 'none' ? null : cpus, model, threads, context, maxTokens, rounds,
  concurrency, ollamaParallel, mistlParallel, warm: [], failed: [], direct: [], cold: [], phases: [] };
for (let i = 0; i < pairs; i++) {
  const order = i % 2 ? ['ollama', 'mistl'] : ['mistl', 'ollama'];
  const files = {};
  for (const engine of order) {
    log(`warm pair ${i} ${engine}`);
    try { files[engine] = await capture(engine, `warm${i}`); } catch (error) {
      summary.failed.push({ pair: i, engine, error: error.message.slice(0, 2000) });
    }
  }
  if (!files.mistl || !files.ollama) continue;
  const result = compareFiles(files.mistl, files.ollama);
  const engineContextSwitches = Object.fromEntries(Object.entries(files)
    .map(([e, f]) => [e, JSON.parse(readFileSync(f, 'utf8')).engineContextSwitches]));
  summary.warm.push({ pair: i, order, loadavg: loadavg(), engineContextSwitches, result });
  writeFileSync(path.join(out, `warm${i}-compare.json`), JSON.stringify(result, null, 2));
}

// The two bundled llama-server binaries started directly with the same
// arguments, without mistl's API or Ollama's scheduler in front. This splits
// a difference between the engines from one in the layer in front of them.
const engines = { mistl: path.join(engineDir, 'llama-server'),
  ollama: path.join(path.dirname(path.dirname(spawnSync('readlink', ['-f', ollamaBin], { encoding: 'utf8' }).stdout.trim())), 'lib/ollama/llama-server') };
async function direct(engine, tag) {
  const port = engine === 'mistl' ? '21613' : '21614';
  const [cmd, argv] = pinned('engine', [engines[engine], '-m', gguf, '--host', '127.0.0.1', '--port', port, '--offline',
    '-np', '1', '-c', context, '-a', model, '--chat-template-kwargs', '{"enable_thinking":false}', '-t', threads,
    '--device', 'none', '-ngl', '0']);
  const child = spawn(cmd, argv, { env: { PATH: '/usr/bin:/bin', LD_LIBRARY_PATH: path.dirname(engines[engine]) },
    stdio: ['ignore', openSync(path.join(out, `${tag}-${engine}.log`), 'w'), 'ignore'] });
  const exited = new Promise(r => child.once('exit', r));
  let text;
  try {
    await until(`http://127.0.0.1:${port}/health`);
    text = await bench(engine, `http://127.0.0.1:${port}/v1`, model, gguf, `llama-server direct`, 'direct');
  } finally {
    child.kill('SIGTERM');
    await exited;
    await sleep(1000);
  }
  const file = path.join(out, `${tag}-${engine}.json`);
  writeFileSync(file, text);
  return file;
}
for (let i = 0; i < directPairs; i++) {
  const order = i % 2 ? ['ollama', 'mistl'] : ['mistl', 'ollama'];
  const files = {};
  for (const engine of order) { log(`direct pair ${i} ${engine}`); files[engine] = await direct(engine, `direct${i}`); }
  const result = compareFiles(files.mistl, files.ollama);
  summary.direct.push({ pair: i, order, loadavg: loadavg(), result });
}
const save = () => writeFileSync(path.join(out, 'summary.json'), JSON.stringify(summary, null, 2));
save();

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
    let second, loaded;
    try {
      first = await completion(urls[engine], names[engine], prompt, Number(maxTokens), 300_000);
      second = await completion(urls[engine], names[engine], prompt, Number(maxTokens), 300_000);
      loaded = await checkLoaded(work, ggufSha256, `cold ${i} ${engine}`);
    } finally {
      if (engine === 'ollama') await stopOllama(); else await stopMistl();
    }
    summary.cold.push({ run: i, engine, loadavg: loadavg(), serveMs, loadedSha256: loaded.sha256,
      coldTtftMs: first.ttftMs, startToFirstTokenMs: (serveMs ?? 0) + first.ttftMs,
      coldCompletionTokens: first.completionTokens, warmCachedPromptTokens: second.cachedPromptTokens, coldOutputSha256: first.outputSha256,
      warmTtftMs: second.ttftMs, warmOutputSha256: second.outputSha256 });
  }
}
save();

// Where `mistl lm serve` spends its time, from an strace of its process tree
// (execve, openat and connect only, filtered in the kernel) and the engine's
// own log clock. All times are ms after the CLI's execve.
function phasesFromTrace(text, engineLog) {
  const rows = text.split('\n').map(l => /^(\d+)\s+(\d+\.\d+)\s+(.*)$/.exec(l)).filter(Boolean)
    .map(([, pid, t, rest]) => ({ pid, t: Number(t) * 1000, rest }));
  // strace splits a call that another thread interrupts into "unfinished" and "resumed".
  const execs = rows.filter(r => r.rest.startsWith('execve(') && (r.rest.endsWith('= 0') ||
    r.rest.endsWith('<unfinished ...>') && rows.some(x => x.pid === r.pid && x.t >= r.t && /^<\.\.\. execve resumed>.*= 0$/.test(x.rest))));
  const cli = execs[0], sup = execs.find(r => r.rest.includes('__supervise'));
  const eng = execs.find(r => r.rest.includes('llama-server'));
  if (!cli || !sup || !eng) throw new Error('The trace lacks the CLI, supervisor or engine start.');
  const first = (pid, re) => rows.find(r => r.pid === pid && re.test(r.rest))?.t ?? null;
  const dirRe = /openat\(.*engines\/b\d+-[^/"]+", O_RDONLY\|O_NONBLOCK\|O_CLOEXEC\|O_DIRECTORY/;
  const modelRe = /openat\(.*verified\.json"/;
  const port = /listening on http:\/\/127\.0\.0\.1:(\d+)/.exec(engineLog)?.[1];
  // llama.cpp log lines start with M.SS.mmm.uuu since the engine started.
  const offset = re => {
    const m = new RegExp(`^(\\d+)\\.(\\d+)\\.(\\d+)\\.(\\d+) .*${re}`, 'm').exec(engineLog);
    return m ? (+m[1] * 60 + +m[2]) * 1000 + +m[3] + +m[4] / 1000 : null;
  };
  const at = t => t === null ? null : t - cli.t;
  const fromEngine = re => { const o = offset(re); return o === null ? null : at(eng.t) + o; };
  return {
    cliT0: cli.t,
    cliVerifyStart: at(first(cli.pid, dirRe)), cliModelChecked: at(first(cli.pid, modelRe)),
    supervisorExec: at(sup.t), supervisorVerifyStart: at(first(sup.pid, dirRe)),
    supervisorModelChecked: at(first(sup.pid, modelRe)), engineExec: at(eng.t),
    engineLoadStart: fromEngine('loading model'), engineThreadpool: fromEngine('threadpool init'),
    engineListening: fromEngine('listening on'),
    supervisorSawReady: port ? at(first(sup.pid, new RegExp(`connect\\(.*htons\\(${port}\\)`))) : null,
    published: at(first(sup.pid, /openat\(.*cache\/run\/[0-9a-f]+\.[0-9a-f]+\.tmp"/)),
    cliExit: at(rows.find(r => r.pid === cli.pid && /^\+\+\+ exited/.test(r.rest))?.t ?? null),
  };
}
for (let i = 0; i < phaseRuns; i++) {
  log(`phases ${i}`);
  await startMistlFront();
  const traceFile = path.join(out, `phases${i}.strace`);
  const [cmd, argv] = pinned('engine', ['strace', '-f', '--seccomp-bpf', '-ttt', '-e', 'trace=execve,openat,connect',
    '-o', traceFile, ...mistlArgs(serveArgs)]);
  const tracer = spawn(cmd, argv, { env: menv, stdio: 'ignore' });
  const traced = new Promise(r => tracer.once('exit', r));
  // strace keeps following the detached supervisor, so watch for the CLI's exit.
  let cliPid = null, done = false;
  for (let n = 0; n < 30_000 && !done; n++) {
    const text = existsSync(traceFile) ? readFileSync(traceFile, 'utf8') : '';
    cliPid ??= /^(\d+)\s/.exec(text)?.[1] ?? null;
    done = Boolean(cliPid) && new RegExp(`^${cliPid}\\s+\\S+\\s+\\+\\+\\+ exited`, 'm').test(text);
    if (!done) await sleep(2);
  }
  if (!done) throw new Error('mistl lm serve did not finish under strace.');
  const sent = wall();
  const first = await completion(urls.mistl, model, prompt, Number(maxTokens), 300_000);
  const loaded = await checkLoaded(work, ggufSha256, `phases ${i}`).catch(async error => { await stopMistl(); throw error; });
  mistl('front', 'lm', 'stop');
  await traced;
  const logDir = path.join(work, 'cache/logs');
  const engineLog = readdirSync(logDir).filter(f => f.endsWith('.engine.log')).map(f => path.join(logDir, f))
    .sort((a, b) => statSync(b).mtimeMs - statSync(a).mtimeMs)[0];
  try {
    const { cliT0, ...p } = phasesFromTrace(readFileSync(traceFile, 'utf8'), readFileSync(engineLog, 'utf8'));
    summary.phases.push({ run: i, loadavg: loadavg(), ...p, requestSent: sent - cliT0,
      firstToken: sent - cliT0 + first.ttftMs, ttftMs: first.ttftMs, loadedSha256: loaded.sha256, outputSha256: first.outputSha256 });
  } catch (error) {
    summary.phases.push({ run: i, error: error.message });
  }
  await stopMistl();
  save();
}
console.log(JSON.stringify(summary, null, 2));
