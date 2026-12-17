import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { reduceEvidence } from './reduce-lm-model-evidence.mjs';

const cli = fileURLToPath(new URL('./reduce-lm-model-evidence.mjs', import.meta.url));
const hex = ch => ch.repeat(64);
function fixture(model = 'sample:1b', weight = 'a') {
  const request = (q, completionTokens = 5, ttftMs = 10) => ({
    promptSha256: hex(q), outputSha256: hex('f'), ttftMs, totalMs: 50, promptTokens: 20, completionTokens,
    promptTokensPerSec: null, decodeTokensPerSec: null, finishReason: 'stop', sawReasoning: false,
  });
  return { captureSha256: hex('b'), capture: {
    engine: 'mistl', protocol: 2, reasoningEffort: 'none', model, ggufSha256: hex(weight),
    device: 'cpu', version: 'fixture', backend: 'llama.cpp', environment: 'test',
    hardware: { platform: 'linux', arch: 'x64', os: 'fixture', cpu: 'fixture', logicalCpus: 2, ramBytes: 1000 },
    context: 1024, threads: 2, rounds: 1, concurrency: 2, maxTokens: 32,
    trials: [
      { width: 1, firstRequest: true, wallMs: 100, requests: [request('1', 5, 25)] },
      { width: 1, firstRequest: false, wallMs: 100, requests: [request('2')] },
      { width: 2, firstRequest: false, wallMs: 100, requests: [request('3'), request('4', 7, 12)] },
    ],
  } };
}

test('summarizes separate first, serial and parallel evidence without inferring quality', () => {
  const r = reduceEvidence([fixture(), fixture('sample:2b', 'e')], { provenance: 'fixture', expected: ['missing'] });
  assert.equal(r.provenance.kind, 'fixture');
  assert.equal(r.recommendation, null);
  assert.deepEqual(r.missingModels, ['missing']);
  assert.equal(r.models[0].firstApiRequest.ttftMs.median, 25);
  assert.equal(r.models[0].warmSingle.batchTokensPerSecond.median, 50);
  assert.equal(r.models[0].warmParallel.batchTokensPerSecond.median, 120);
  assert.equal(r.models[0].warmParallel.ttftMs.median, 11);
  assert.equal(r.models[0].warmParallel.engineDecodeTokensPerSecond, null);
});

test('rejects incompatible hardware, backend, context and token workload, and duplicate identity', () => {
  for (const mutate of [
    c => { c.hardware.cpu = 'other'; }, c => { c.backend = 'other'; }, c => { c.context *= 2; },
    c => { c.maxTokens++; }, c => { c.threads++; }, c => { c.device = 'other'; },
    c => { c.trials[2].requests[1].promptSha256 = hex('9'); },
  ]) {
    const other = fixture('another');
    mutate(other.capture);
    assert.throws(() => reduceEvidence([fixture(), other]), /Incompatible/);
  }
  assert.throws(() => reduceEvidence([fixture(), fixture()]), /Duplicate/);
  assert.throws(() => reduceEvidence([fixture()], { provenance: 'local-measured' }), /run-id/);
  assert.equal(reduceEvidence([fixture()], { provenance: 'local-measured', runId: 'operator-run-1' }).provenance.independentlyVerified, false);
});

test('preserves evidence gaps rather than treating missing usage as zero', () => {
  const f = fixture();
  f.capture.trials[2].requests[0].completionTokens = null;
  f.capture.trials[2].requests[0].sawReasoning = true;
  const m = reduceEvidence([f]).models[0];
  assert.equal(m.warmParallel.batchTokensPerSecond, null);
  assert.ok(m.missingEvidence.some(s => s.includes('completion-token usage')));
  assert.ok(m.missingEvidence.some(s => s.includes('reasoning observed')));
});

test('CLI leaves no file by default and only creates an explicitly named new file', t => {
  const dir = mkdtempSync(join(tmpdir(), 'mistl-model-evidence-fixture-'));
  t.after(() => rmSync(dir, { force: true, recursive: true }));
  writeFileSync(join(dir, 'capture.json'), JSON.stringify(fixture().capture));
  const run = (...args) => spawnSync(process.execPath, [cli, 'capture.json', '--provenance', 'fixture', ...args],
    { cwd: dir, encoding: 'utf8', timeout: 5000 });
  const print = run();
  assert.equal(print.status, 0, print.stderr);
  assert.deepEqual(readdirSync(dir), ['capture.json']);
  assert.equal(JSON.parse(print.stdout).models.length, 1);
  assert.equal(run('--output', 'new.json').status, 0);
  assert.equal(run('--output', 'new.json').status, 1);
  assert.equal(JSON.parse(readFileSync(join(dir, 'new.json'))).provenance.kind, 'fixture');
});
