#!/usr/bin/env node
// Model identity of scripts/run-lm-ollama-cpu.mjs with the real engines: a
// real `mistl`, a real Ollama and a cached GGUF. Not part of CI (it needs the
// model, Ollama and several minutes); the offline version with fake engines is
// scripts/test-lm-ollama-identity.mjs (`npm run test:lm-benchmark`).
//
//   node scripts/test-lm-ollama-real.mjs --mistl target/release/mistl --work DIR \
//     [--ollama /usr/local/bin/ollama] [--model qwen3:0.6b]
//
// DIR is prepared as for run-lm-ollama-cpu.mjs (the model already in
// DIR/cache). Linux only; ports 21611-21614 on 127.0.0.1 must be free.
//  1. Puts a decoy GGUF that sorts first next to the model and runs a short
//     run-lm-ollama-cpu.mjs: every capture and cold run must have loaded the
//     GGUF MISTL loads, which must match MISTL's verified.json.
//  2. Imports a different GGUF (the model with padding appended: still
//     loadable, another SHA-256) into a separate Ollama instance and checks
//     that the identity check rejects what that Ollama engine loaded.
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { appendFileSync, copyFileSync, mkdirSync, openSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { parseArgs } from 'node:util';
import { completion } from './bench-lm-ollama.mjs';
import { checkLoaded, engineProcesses, fileSha256 } from './lm-loaded-model.mjs';

const { values: v } = parseArgs({ options: { mistl: { type: 'string' }, work: { type: 'string' },
  ollama: { type: 'string' }, model: { type: 'string' } } });
if (!v.mistl || !v.work) throw new Error('Usage: see the header of scripts/test-lm-ollama-real.mjs.');
const work = path.resolve(v.work), ollamaBin = v.ollama ?? '/usr/local/bin/ollama', model = v.model ?? 'qwen3:0.6b';
const modelDir = path.join(work, 'cache/models', model.replace(':', '-'));
const verified = JSON.parse(readFileSync(path.join(modelDir, 'verified.json'), 'utf8')).sha256;
const log = m => console.error(`[test-lm-ollama-real] ${m}`);

// 1. The whole driver with a decoy next to the model.
const decoy = path.join(modelDir, '000-decoy.gguf');
writeFileSync(decoy, Buffer.concat([Buffer.from('GGUF'), Buffer.alloc(1 << 20, 7)]));
let run;
try {
  log('short run-lm-ollama-cpu.mjs with a decoy GGUF in the model directory');
  run = spawnSync(process.execPath, [path.join(import.meta.dirname, 'run-lm-ollama-cpu.mjs'), '--mistl', path.resolve(v.mistl),
    '--ollama', ollamaBin, '--work', work, '--model', model, '--layout', 'none', '--threads', '4', '--pairs', '2',
    '--rounds', '1', '--cold', '1', '--direct', '1', '--max-tokens', '64', '--out', 'identity-real'],
  { encoding: 'utf8', timeout: 1_200_000, stdio: ['ignore', 'pipe', 'inherit'] });
} finally { rmSync(decoy, { force: true }); }
assert.equal(run.status, 0, 'run-lm-ollama-cpu.mjs failed');
const out = path.join(work, 'identity-real');
const summary = JSON.parse(readFileSync(path.join(out, 'summary.json'), 'utf8'));
assert.equal(summary.ggufSha256, verified, 'the benchmarked GGUF is not the one MISTL verified');
assert.notEqual(path.basename(summary.gguf), path.basename(decoy));
assert.deepEqual(summary.failed, []);
assert.equal(summary.warm.length, 2);
for (const tag of ['warm0', 'warm1', 'direct0']) for (const engine of ['mistl', 'ollama']) {
  const c = JSON.parse(readFileSync(path.join(out, `${tag}-${engine}.json`), 'utf8'));
  assert.equal(c.loadedSha256, verified, `${tag} ${engine}`);
}
assert.ok(summary.cold.length === 2 && summary.cold.every(c => c.loadedSha256 === verified));
log(`all captures loaded ${verified}`);

// 2. A real Ollama engine on a different GGUF must be rejected.
const neg = path.join(work, 'identity-real-other');
rmSync(neg, { recursive: true, force: true });
mkdirSync(neg, { recursive: true });
const other = path.join(neg, 'other.gguf');
copyFileSync(summary.gguf, other);
appendFileSync(other, Buffer.alloc(4096));
const otherSha = await fileSha256(other);
assert.notEqual(otherSha, verified);
writeFileSync(path.join(neg, 'Modelfile'), `FROM ${other}\nPARAMETER num_ctx 4096\n`);
const env = { HOME: path.join(work, 'home'), PATH: '/usr/bin:/bin', OLLAMA_HOST: '127.0.0.1:21611',
  OLLAMA_MODELS: path.join(neg, 'ollama'), OLLAMA_LLM_LIBRARY: 'cpu', OLLAMA_NOPRUNE: '1', CUDA_VISIBLE_DEVICES: '',
  HIP_VISIBLE_DEVICES: '', ROCR_VISIBLE_DEVICES: '', GGML_VK_VISIBLE_DEVICES: '' };
const fd = openSync(path.join(neg, 'ollama.log'), 'a');
const serve = spawn(ollamaBin, ['serve'], { env, stdio: ['ignore', fd, fd] });
const exited = new Promise(r => serve.once('exit', r));
try {
  for (let i = 0; ; i++) {
    try { if ((await fetch('http://127.0.0.1:21611/api/version')).ok) break; } catch {}
    if (i > 300) throw new Error('ollama serve did not answer');
    await new Promise(r => setTimeout(r, 100));
  }
  const created = spawnSync(ollamaBin, ['create', 'bench:other', '-f', path.join(neg, 'Modelfile')], { env, encoding: 'utf8' });
  assert.equal(created.status, 0, created.stderr);
  await completion('http://127.0.0.1:21611/v1', 'bench:other', 'Say hello.', 16, 300_000);
  const procs = engineProcesses(neg);
  assert.ok(procs.length > 0, 'Ollama started no llama-server for the other GGUF');
  assert.equal((await checkLoaded(neg, otherSha, 'other')).sha256, otherSha);
  await assert.rejects(checkLoaded(neg, verified, 'ollama on another GGUF'), /Refusing to compare different models/);
  log(`Ollama loaded ${otherSha} and the check refused it against ${verified}`);
} finally {
  serve.kill('SIGTERM');
  await exited;
}
log('ok');
