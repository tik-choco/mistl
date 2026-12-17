#!/usr/bin/env node
// Read-only unless --output explicitly names a new file.
import { createHash } from 'node:crypto';
import { readFileSync, statSync, writeFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';

const HEX = /^[0-9a-f]{64}$/;
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const text = value => typeof value === 'string' && value.trim().length > 0 && value.length <= 500;
const integer = (value, min, max) => Number.isSafeInteger(value) && value >= min && value <= max;
const number = (value, min = 0) => typeof value === 'number' && Number.isFinite(value) && value >= min;
const optionally = (value, check) => value === null || check(value);
const canonical = val => Array.isArray(val) ? val.map(canonical) : val && typeof val === 'object'
  ? Object.fromEntries(Object.keys(val).sort().map(k => [k, canonical(val[k])])) : val;
const encode = val => JSON.stringify(canonical(val));
const contextFields = ['protocol', 'reasoningEffort', 'engine', 'version', 'device', 'backend',
  'environment', 'hardware', 'context', 'threads', 'maxTokens', 'rounds', 'concurrency'];

function stats(values) {
  const xs = values.filter(Number.isFinite).sort((a, b) => a - b);
  return xs.length ? { n: xs.length, median: (xs[Math.floor((xs.length - 1) / 2)] + xs[Math.floor(xs.length / 2)]) / 2,
    p95: xs[Math.ceil(xs.length * .95) - 1] } : null;
}
function validate(c) {
  if (c?.protocol !== 2 || c.engine !== 'mistl' || c.reasoningEffort !== 'none' || !HEX.test(c.ggufSha256 ?? '') ||
      ['model', 'version', 'device', 'backend', 'environment'].some(k => !text(c[k])) ||
      !integer(c.context, 256, 2_000_000) || !integer(c.threads, 1, 1024) ||
      !integer(c.rounds, 1, 100) || !integer(c.concurrency, 1, 32) ||
      !integer(c.maxTokens, 1, Math.min(8192, c.context - 128)) ||
      !c.hardware || ['platform', 'arch', 'os', 'cpu'].some(k => !text(c.hardware[k])) ||
      !integer(c.hardware.logicalCpus, 1, 8192) ||
      !integer(c.hardware.ramBytes, 1, Number.MAX_SAFE_INTEGER)) {
    throw new Error('Expected a MISTL v2 capture with hardware, backend, GGUF and generation provenance.');
  }
  const layout = [[1, true], ...Array.from({ length: c.rounds }, () => [1, false]),
    ...Array.from({ length: c.concurrency > 1 ? c.rounds : 0 }, () => [c.concurrency, false])];
  if (!Array.isArray(c.trials) || c.trials.length !== layout.length) throw new Error('Invalid trial layout.');
  for (const [i, t] of c.trials.entries()) {
    if (!t || t.width !== layout[i][0] || t.firstRequest !== layout[i][1] || !number(t.wallMs, Number.MIN_VALUE) ||
        !Array.isArray(t.requests) || t.requests.length !== t.width) throw new Error('Invalid trial layout or duration.');
    for (const r of t.requests) {
      const tokenCount = v => integer(v, 0, 2_000_000);
      if (!r || !HEX.test(r.promptSha256 ?? '') || !HEX.test(r.outputSha256 ?? '') ||
          !number(r.ttftMs) || !number(r.totalMs, r.ttftMs) || r.totalMs > t.wallMs + 10 ||
          !optionally(r.promptTokens, tokenCount) || !optionally(r.completionTokens, tokenCount) ||
          !optionally(r.promptTokensPerSec, n => number(n, Number.MIN_VALUE)) ||
          !optionally(r.decodeTokensPerSec, n => number(n, Number.MIN_VALUE)) ||
          typeof r.sawReasoning !== 'boolean' || !text(r.finishReason)) throw new Error('Invalid request evidence.');
    }
  }
  return Object.fromEntries(contextFields.map(k => [k, c[k]]));
}

function sample(rows) {
  const reqs = rows.flatMap(t => t.requests);
  const batchRates = rows.map(t => t.requests.some(r => r.completionTokens === null)
    ? null : t.requests.reduce((sum, r) => sum + r.completionTokens, 0) * 1000 / t.wallMs);
  return {
    batches: rows.length, requests: reqs.length,
    ttftMs: stats(reqs.map(r => r.ttftMs)),
    batchTokensPerSecond: stats(batchRates),
    engineDecodeTokensPerSecond: stats(reqs.map(r => r.decodeTokensPerSec)),
    enginePromptTokensPerSecond: stats(reqs.map(r => r.promptTokensPerSec)),
    promptTokens: stats(reqs.map(r => r.promptTokens)),
    completionTokens: stats(reqs.map(r => r.completionTokens)),
    reasoningObserved: reqs.some(r => r.sawReasoning),
  };
}
export function reduceEvidence(inputs, { provenance = 'unverified', runId, expected = [] } = {}) {
  if (!['local-measured', 'fixture', 'unverified'].includes(provenance) ||
      (provenance === 'local-measured' && !text(runId)) || !inputs.length) {
    throw new Error('Use --provenance local-measured with a --run-id, fixture, or unverified.');
  }
  const missing = ['model quality/fitness', 'quantization label (weights are identified by GGUF SHA-256)',
    'cold startup/model load, RAM/VRAM and power', 'independent verification of source and effective backend settings'];
  if (provenance !== 'local-measured') missing.push('operator-attested local measurement');
  const profiles = new Map();
  let profile, workload;
  for (const { capture: c, captureSha256 } of inputs) {
    const settings = validate(c);
    if (!HEX.test(captureSha256 ?? '')) throw new Error('Missing source capture SHA-256.');
    const order = c.trials.map(t => t.requests.map(r => r.promptSha256));
    if (profile === undefined) { profile = settings; workload = order; }
    else if (encode(profile) !== encode(settings) || encode(workload) !== encode(order)) {
      throw new Error('Incompatible hardware/backend/generation profile or workload; reduce separately.');
    }
    if (profiles.has(c.model)) throw new Error('Duplicate model name; reduce separate sessions or GGUF variants separately.');
    const warmSingle = sample(c.trials.filter(t => !t.firstRequest && t.width === 1));
    const warmParallel = c.concurrency > 1 ? sample(c.trials.filter(t => t.width === c.concurrency)) : null;
    const gaps = [];
    for (const [phase, data] of [['single', warmSingle], ['parallel', warmParallel]]) {
      if (!data) { gaps.push(`${phase}: not captured`); continue; }
      if ((data.batchTokensPerSecond?.n ?? 0) !== data.batches) gaps.push(`${phase}: incomplete completion-token usage`);
      if ((data.engineDecodeTokensPerSecond?.n ?? 0) !== data.requests) gaps.push(`${phase}: incomplete engine decode rates`);
      if ((data.enginePromptTokensPerSecond?.n ?? 0) !== data.requests) gaps.push(`${phase}: incomplete engine prompt rates`);
      if (data.reasoningObserved) gaps.push(`${phase}: reasoning observed despite a reasoning-disabled profile`);
    }
    profiles.set(c.model, { model: c.model, ggufSha256: c.ggufSha256, captureSha256,
      firstApiRequest: sample(c.trials.slice(0, 1)), warmSingle, warmParallel, missingEvidence: gaps });
  }
  return {
    schemaVersion: 1, profile, workloadSha256: sha(encode(workload)),
    provenance: { kind: provenance, runId: runId ?? null, independentlyVerified: false },
    models: [...profiles.values()], missingModels: [...new Set(expected)].filter(m => !profiles.has(m)),
    missingEvidence: missing, recommendation: null,
  };
}

function loadCapture(path) {
  const info = statSync(path);
  if (!info.isFile() || info.size > 8_000_000) throw new Error('Capture must be a regular JSON file at most 8 MB.');
  const bytes = readFileSync(path);
  return { capture: JSON.parse(bytes), captureSha256: sha(bytes) };
}
function main() {
  const { values, positionals } = parseArgs({ allowPositionals: true, options: {
    provenance: { type: 'string' }, 'run-id': { type: 'string' }, 'expect-model': { type: 'string', multiple: true },
    output: { type: 'string' },
  } });
  if (!positionals.length || positionals.length > 64) throw new Error('Supply 1–64 capture JSON files; see docs/lm-model-evidence.md.');
  const summary = reduceEvidence(positionals.map(loadCapture), {
    provenance: values.provenance, runId: values['run-id'], expected: values['expect-model'],
  });
  const json = JSON.stringify(summary, null, 2) + '\n';
  if (values.output) writeFileSync(values.output, json, { flag: 'wx', mode: 0o600 });
  else process.stdout.write(json);
}
if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try { main(); } catch (err) { console.error(err.message); process.exitCode = 1; }
}
