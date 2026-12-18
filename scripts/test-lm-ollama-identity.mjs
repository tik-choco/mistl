// Model identity in scripts/run-lm-ollama-cpu.mjs, without a real model:
// fake `mistl`, `ollama` and `llama-server` programs stand in for the
// engines, and the model directory holds a second GGUF next to the one MISTL
// loads. Needs Linux (/proc) and free ports 21611-21615 on 127.0.0.1.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { compare } from './bench-lm-ollama.mjs';
import { checkLoaded, engineProcesses } from './lm-loaded-model.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
const sha = b => createHash('sha256').update(b).digest('hex');
const loads = 'Model-Q8_0.gguf', other = 'Aaa-other-Q4_0.gguf';
const loadsBytes = Buffer.from('GGUF fake model that MISTL loads\n'), otherBytes = Buffer.from('GGUF a different fake model\n');

const script = (file, body) => {
  writeFileSync(file, `#!${process.execPath}\n${body}`);
  chmodSync(file, 0o755);
};
const engine = `
import http from 'node:http';
const a = process.argv.slice(2);
const sse = 'data: {"choices":[{"delta":{"content":"answer"},"finish_reason":"stop"}]}\\n\\n' +
  'data: {"usage":{"prompt_tokens":20,"completion_tokens":2}}\\n\\ndata: [DONE]\\n\\n';
http.createServer((req, res) => {
  if (req.url === '/health') return res.end('ok');
  req.resume();
  req.on('end', () => { res.writeHead(200, { 'content-type': 'text/event-stream' }); res.end(sse); });
}).listen(Number(a[a.indexOf('--port') + 1]), '127.0.0.1');
process.on('SIGTERM', () => process.exit(0));
`;
// mistl resolves the model name to one catalog file, like crates/mistlm.
const mistl = `
import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import path from 'node:path';
const a = process.argv.slice(2), rest = a.slice(a.indexOf('--no-tray') + 1);
const state = a[a.indexOf('--state-dir') + 1];
mkdirSync(state, { recursive: true });
const pidFile = path.join(state, 'engine.pid');
const cache = process.env.MISTLM_CACHE_DIR;
if (rest[0] === '--version') console.log('mistl 0.0.0-fake');
else if (rest[0] === 'lm' && rest.includes('serve')) {
  const model = rest[rest.indexOf('serve') + 1];
  const child = spawn(path.join(cache, 'engines/b13358-linux-x86_64/llama-server'),
    ['-m', path.join(cache, 'models', model.replace(':', '-'), ${JSON.stringify(loads)}), '--port', '21612'],
    { detached: true, stdio: 'ignore' });
  child.unref();
  writeFileSync(pidFile, String(child.pid));
  for (let i = 0; i < 100; i++) {
    try { if ((await fetch('http://127.0.0.1:21612/health')).ok) process.exit(0); } catch {}
    await new Promise(r => setTimeout(r, 50));
  }
  process.exit(1);
} else if (rest[0] === 'lm' && rest[1] === 'stop' && existsSync(pidFile)) {
  const pid = Number(readFileSync(pidFile, 'utf8'));
  try { process.kill(pid, 'SIGTERM'); } catch {}
  for (let i = 0; i < 100; i++) {
    try { process.kill(pid, 0); } catch { break; }
    await new Promise(r => setTimeout(r, 20));
  }
}
`;
// ollama imports FROM into a blob. If WORK/fake-ollama-loads exists, its
// engine loads that file instead, as a broken import or tag mix-up would.
const ollama = `
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { copyFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import http from 'node:http';
import path from 'node:path';
const a = process.argv.slice(2), models = process.env.OLLAMA_MODELS;
const engine = path.join(path.dirname(path.dirname(process.argv[1])), 'lib/ollama/llama-server');
if (a[0] === '--version') console.log('ollama version is 0.0.0-fake');
else if (a[0] === 'create') {
  const from = /^FROM (.*)$/m.exec(readFileSync(a[a.indexOf('-f') + 1], 'utf8'))[1];
  const blob = path.join(models, 'blobs', 'sha256-' + createHash('sha256').update(readFileSync(from)).digest('hex'));
  mkdirSync(path.dirname(blob), { recursive: true });
  copyFileSync(from, blob);
  writeFileSync(path.join(models, 'imported'), blob);
} else if (a[0] === 'serve') {
  let child = null;
  const override = path.join(path.dirname(models), 'fake-ollama-loads');
  http.createServer((req, res) => {
    if (req.url === '/api/version') return res.end('{"version":"0.0.0-fake"}');
    if (!child) {
      const file = existsSync(override) ? readFileSync(override, 'utf8') : readFileSync(path.join(models, 'imported'), 'utf8');
      child = spawn(engine, ['-m', file, '--port', '21615'], { stdio: 'ignore' });
    }
    req.resume();
    req.on('end', () => {
      res.writeHead(200, { 'content-type': 'text/event-stream' });
      res.end('data: {"choices":[{"delta":{"content":"answer"},"finish_reason":"stop"}]}\\n\\n' +
        'data: {"usage":{"prompt_tokens":20,"completion_tokens":2}}\\n\\ndata: [DONE]\\n\\n');
    });
  }).listen(21611, '127.0.0.1');
  process.on('SIGTERM', () => { child?.kill('SIGTERM'); process.exit(0); });
}
`;

function fixture(t) {
  const root = mkdtempSync(path.join(process.env.TMPDIR ?? tmpdir(), 'lm-identity-'));
  t.after(() => {
    for (const p of engineProcesses(root)) try { process.kill(Number(p.pid), 'SIGKILL'); } catch {}
    rmSync(root, { recursive: true, force: true });
  });
  const work = path.join(root, 'work'), modelDir = path.join(work, 'cache/models/fake-1b');
  mkdirSync(modelDir, { recursive: true });
  // The other GGUF is written first and sorts first: the old "first .gguf" pick.
  writeFileSync(path.join(modelDir, other), otherBytes);
  writeFileSync(path.join(modelDir, loads), loadsBytes);
  const engineDir = path.join(work, 'cache/engines/b13358-linux-x86_64');
  mkdirSync(engineDir, { recursive: true });
  mkdirSync(path.join(root, 'bin'));
  mkdirSync(path.join(root, 'lib/ollama'), { recursive: true });
  script(path.join(engineDir, 'llama-server'), engine);
  script(path.join(root, 'lib/ollama/llama-server'), engine);
  script(path.join(root, 'bin/mistl'), mistl);
  script(path.join(root, 'bin/ollama'), ollama);
  return { root, work, modelDir };
}

async function run({ root, work }) {
  const child = spawn(process.execPath, [path.join(here, 'run-lm-ollama-cpu.mjs'), '--mistl', path.join(root, 'bin/mistl'),
    '--ollama', path.join(root, 'bin/ollama'), '--work', work, '--layout', 'none', '--model', 'fake:1b',
    '--pairs', '1', '--rounds', '1', '--cold', '1', '--direct', '0', '--phases', '0', '--context', '4096', '--max-tokens', '64'],
  { stdio: ['ignore', 'pipe', 'pipe'] });
  let stderr = '';
  child.stdout.resume();
  child.stderr.setEncoding('utf8').on('data', x => { stderr += x; });
  const [code] = await once(child, 'close');
  return { code, stderr, summary: () => JSON.parse(readFileSync(path.join(work, 'results/summary.json'), 'utf8')) };
}

test('benchmarks the GGUF MISTL loads, not the first one in its directory', { skip: process.platform !== 'linux' }, async t => {
  const f = fixture(t);
  const r = await run(f);
  assert.equal(r.code, 0, r.stderr);
  const s = r.summary();
  assert.equal(path.basename(s.gguf), loads);
  assert.equal(s.ggufSha256, sha(loadsBytes));
  assert.deepEqual(s.failed, []);
  assert.equal(s.warm.length, 1);
  assert.equal(s.cold.length, 2);
  assert.ok(s.cold.every(c => c.loadedSha256 === sha(loadsBytes)));
  for (const engine of ['mistl', 'ollama']) {
    const c = JSON.parse(readFileSync(path.join(f.work, `results/warm0-${engine}.json`), 'utf8'));
    assert.equal(c.loadedSha256, sha(loadsBytes));
    assert.equal(c.ggufSha256, sha(loadsBytes));
  }
  assert.deepEqual(engineProcesses(f.root), []);
});

test('refuses to compare when Ollama loads another GGUF from the same directory', { skip: process.platform !== 'linux' }, async t => {
  const f = fixture(t);
  writeFileSync(path.join(f.work, 'fake-ollama-loads'), path.join(f.modelDir, other));
  const r = await run(f);
  // The cold run checks too and stops the whole run.
  assert.notEqual(r.code, 0);
  assert.match(r.stderr, /cold 0 (mistl|ollama)|Refusing to compare different models/);
  const s = r.summary();
  assert.deepEqual(s.warm, []);
  assert.deepEqual(s.failed.map(x => x.engine), ['ollama']);
  assert.match(s.failed[0].error, new RegExp(`${other}.*sha256 ${sha(otherBytes)}.*Refusing to compare different models`));
  assert.deepEqual(engineProcesses(f.root), []);
});

test('reads the model from mappings and relative -m paths in /proc', async t => {
  const root = mkdtempSync(path.join(process.env.TMPDIR ?? tmpdir(), 'lm-proc-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const work = path.join(root, 'work');
  mkdirSync(path.join(work, 'models'), { recursive: true });
  writeFileSync(path.join(work, 'models', loads), loadsBytes);
  writeFileSync(path.join(work, 'models', other), otherBytes);
  const proc = path.join(root, 'proc');
  const pid = (n, argv, maps) => {
    mkdirSync(path.join(proc, n), { recursive: true });
    writeFileSync(path.join(proc, n, 'cmdline'), argv.join('\0') + '\0');
    writeFileSync(path.join(proc, n, 'maps'), maps);
    symlinkSync(work, path.join(proc, n, 'cwd'));
  };
  pid('10', [`${work}/llama-server`, '-m', `models/${loads}`], '');
  pid('11', ['/usr/bin/unrelated', '-m', `${work}/models/${other}`], '');
  assert.equal((await checkLoaded(work, sha(loadsBytes), 'x', proc)).paths[0], path.join(work, 'models', loads));
  // The same engine also maps the other file: not the declared model.
  writeFileSync(path.join(proc, '10', 'maps'),
    `7f0000000000-7f0000001000 r--s 00000000 08:01 42 ${work}/models/${other}\n`);
  await assert.rejects(checkLoaded(work, sha(loadsBytes), 'x', proc), /Refusing to compare/);
  rmSync(path.join(proc, '10'), { recursive: true });
  await assert.rejects(checkLoaded(work, sha(loadsBytes), 'x', proc), /no running llama-server/);
});

test('compare rejects captures whose loaded model differs from the declared GGUF', () => {
  const req = { promptSha256: 'p', outputSha256: 'o', promptTokens: 20, completionTokens: 5, ttftMs: 1, finishReason: 'stop', sawReasoning: false };
  const a = { protocol: 2, reasoningEffort: 'none', ggufSha256: 'h', loadedSha256: 'h', hardware: {}, device: 'cpu', threads: 8,
    context: 4096, environment: 'e', concurrency: 1, maxTokens: 64, rounds: 1, engine: 'mistl', trials: [{ width: 1, tokensPerSec: 4, requests: [req] }] };
  const b = { ...structuredClone(a), engine: 'ollama' };
  assert.equal(compare(a, b)[0].mistlThroughputOverOllama, 1);
  b.loadedSha256 = 'other';
  assert.throws(() => compare(a, b), /did not both load/);
  delete b.loadedSha256;
  assert.throws(() => compare(a, b), /did not both load/);
});
