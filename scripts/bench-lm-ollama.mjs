#!/usr/bin/env node
// Sequential captures: stop the first engine before running the second.
import { createHash } from 'node:crypto';
import { createReadStream, readFileSync } from 'node:fs';
import { cpus, totalmem, platform, arch, release } from 'node:os';
import { performance } from 'node:perf_hooks';
import { pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';

const reasoningEffort = 'none';
const sha = text => createHash('sha256').update(text).digest('hex');
const timing = (n, ms) => n > 0 && ms > 0 ? n / ms * 1000 : null;
const delay = ms => new Promise(resolve => setTimeout(resolve, ms));
const workload = (round, slot) => `Reference ${round}-${slot}. Explain how a bicycle stays balanced while moving. Write a clear 300-word explanation for a beginner, using examples. Answer the question directly without mentioning the reference.`;

export function localUrl(value) {
  const u = new URL(value);
  if (u.protocol !== 'http:' || !['127.0.0.1', '[::1]'].includes(u.hostname) ||
      u.username || u.password || u.search || u.hash || !['/v1', '/v1/'].includes(u.pathname)) {
    throw new Error('Use a literal loopback HTTP URL ending in /v1 (no credentials, query or fragment).');
  }
  return new URL('chat/completions', u.href.endsWith('/') ? u : new URL(u.href + '/'));
}

export async function completion(url, model, prompt, maxTokens, timeoutMs, token) {
  let first = null, usage = null, times = null, reason = null, content = '', done = false, sawReasoning = false;
  const signal = AbortSignal.timeout(timeoutMs);
  const started = performance.now();
  const response = await fetch(localUrl(url), {
    method: 'POST', redirect: 'error', signal,
    headers: { 'content-type': 'application/json', ...(token ? { authorization: `Bearer ${token}` } : {}) },
    body: JSON.stringify({ model, messages: [{ role: 'user', content: prompt }],
      stream: true, stream_options: { include_usage: true }, temperature: 0,
      seed: 42, reasoning_effort: reasoningEffort, max_tokens: maxTokens }),
  });
  if (!response.ok || !response.headers.get('content-type')?.startsWith('text/event-stream')) {
    await response.body?.cancel();
    throw new Error(`Expected a successful SSE response, got HTTP ${response.status}.`);
  }
  const decoder = new TextDecoder();
  let buf = '';
  // Handle CRLF and data split across TCP reads. Ignore SSE comments/metadata.
  const line = s => {
    if (!s.startsWith('data:')) return;
    const data = s.slice(5).trim();
    if (data === '[DONE]') { done = true; return; }
    const obj = JSON.parse(data);
    if (obj.error) throw new Error('Engine returned an SSE error.');
    usage = obj.usage ?? usage;
    times = obj.timings ?? times;
    const c = obj.choices?.[0];
    const delta = c?.delta;
    if ([delta?.reasoning_content, delta?.reasoning].some(t => typeof t === 'string' && t.trim())) sawReasoning = true;
    const t = delta?.content;
    if (typeof t === 'string' && t.length) {
      if (t.trim()) first ??= performance.now();
      content += t;
    }
    reason = c?.finish_reason ?? reason;
  };
  for await (const chunk of response.body) {
    buf += decoder.decode(chunk, { stream: true });
    const lines = buf.split('\n');
    buf = lines.pop();
    if (buf.length > 1_000_000) throw new Error('Invalid SSE: overlong event.');
    lines.forEach(line);
  }
  buf += decoder.decode();
  if (buf) line(buf);
  if (!done || !reason) throw new Error('Incomplete SSE stream: missing finish reason or [DONE].');
  if (first === null) {
    const suffix = sawReasoning ? ' (reasoning text was returned)' : '';
    throw new Error(`Complete SSE stream contained no visible answer (finish: ${reason})${suffix}. Check that reasoning_effort=none is honored and the output budget is sufficient.`);
  }
  const promptTokens = Number.isSafeInteger(usage?.prompt_tokens) ? usage.prompt_tokens : null;
  const completionTokens = Number.isSafeInteger(usage?.completion_tokens) ? usage.completion_tokens : null;
  return { ttftMs: first - started, totalMs: performance.now() - started, promptTokens, completionTokens,
    promptTokensPerSec: timing(times?.prompt_n, times?.prompt_ms),
    decodeTokensPerSec: timing(times?.predicted_n, times?.predicted_ms),
    cachedPromptTokens: usage?.prompt_tokens_details?.cached_tokens ?? times?.cache_n ?? null,
    finishReason: reason, sawReasoning, outputSha256: sha(content) };
}

function stats(list) {
  const xs = list.filter(Number.isFinite).sort((a, b) => a - b);
  return xs.length ? { n: xs.length, median: (xs[Math.floor((xs.length - 1) / 2)] + xs[Math.floor(xs.length / 2)]) / 2,
    p95: xs[Math.ceil(xs.length * .95) - 1] } : null;
}

export function compare(a, b) {
  if (a.engine === b.engine || ![a.engine, b.engine].includes('mistl') || ![a.engine, b.engine].includes('ollama') ||
      a.protocol !== 2 || a.reasoningEffort !== reasoningEffort || !a.ggufSha256 || !a.environment ||
      ['protocol', 'reasoningEffort', 'ggufSha256', 'context', 'device', 'threads', 'environment', 'concurrency', 'maxTokens', 'rounds', 'hardware']
        .some(k => JSON.stringify(a[k]) !== JSON.stringify(b[k]))) {
    throw new Error('Captures must be MISTL and Ollama with identical artifact, workload and shared settings.');
  }
  // run-lm-ollama-cpu.mjs records what the running engine really loaded.
  // Captures from that driver must both carry it, equal to the declared GGUF.
  if ((a.loadedSha256 !== undefined || b.loadedSha256 !== undefined) &&
      [a, b].some(c => c.loadedSha256 !== c.ggufSha256)) {
    throw new Error('The engines did not both load the declared GGUF.');
  }
  const mistl = a.engine === 'mistl' ? a : b, ollama = a.engine === 'ollama' ? a : b;
  const pairs = mistl.trials.map((x, i) => [x, ollama.trials[i]]);
  if (pairs.length !== ollama.trials.length || pairs.some(([x, y]) => !y || x.width !== y.width ||
    x.firstRequest !== y.firstRequest || x.requests.length !== y.requests.length ||
    x.requests.some((q, j) => q.promptSha256 !== y.requests[j].promptSha256))) {
    throw new Error('Captures executed different workloads.');
  }
  return [1, mistl.concurrency].filter((x, i, xs) => xs.indexOf(x) === i).map(width => {
    const trials = pairs.filter(([x]) => x.width === width && !x.firstRequest);
    const matches = trials.flatMap(([x, y]) => x.requests.map((q, j) => [q, y.requests[j]]));
    const equalTokens = matches.length > 0 && matches.every(([q, r]) =>
      q.promptTokens > 0 && q.completionTokens > 0 && q.promptTokens === r.promptTokens &&
      q.completionTokens === r.completionTokens && q.finishReason === r.finishReason);
    const reasoningObserved = matches.some(([q, r]) => q.sawReasoning !== false || r.sawReasoning !== false);
    const exactOutputs = matches.filter(([q, r]) => q.outputSha256 === r.outputSha256).length;
    const m = stats(trials.map(([x]) => x.tokensPerSec)), o = stats(trials.map(([, y]) => y.tokensPerSec));
    return { width, pairs: matches.length, equalTokens, exactOutputs, reasoningObserved,
      mistl: { ttftMs: stats(matches.map(([x]) => x.ttftMs)), tokensPerSec: m },
      ollama: { ttftMs: stats(matches.map(([, y]) => y.ttftMs)), tokensPerSec: o },
      ...(equalTokens && !reasoningObserved && exactOutputs === matches.length && m && o?.median > 0
        ? { mistlThroughputOverOllama: m.median / o.median } : {}),
    };
  });
}

const num = (value, lo, hi) => {
  const n = Number(value);
  if (!Number.isSafeInteger(n) || n < lo || n > hi) throw new Error(`Expected an integer ${lo}–${hi}, got ${value ?? '(missing)'}.`);
  return n;
};

async function main(argv) {
  const { values: v, positionals: p } = parseArgs({ args: argv, allowPositionals: true,
    options: Object.fromEntries(['engine', 'url', 'model', 'gguf', 'context', 'device', 'threads', 'environment', 'backend', 'version', 'rounds', 'concurrency', 'max-tokens', 'timeout-ms'].map(k => [k, { type: 'string' }])) });
  if (p[0] === 'compare' && p.length === 3) return compare(...p.slice(1).map(f => JSON.parse(readFileSync(f, 'utf8'))));
  if (p.length !== 1 || p[0] !== 'capture' || !['mistl', 'ollama'].includes(v.engine) ||
      ['url', 'model', 'gguf', 'device', 'environment', 'backend', 'version'].some(k => !v[k])) {
    throw new Error('See docs/lm-benchmark.md for capture and compare commands.');
  }
  localUrl(v.url);
  const context = num(v.context, 256, 2_000_000);
  const threads = num(v.threads, 1, 1024);
  const rounds = num(v.rounds ?? 5, 1, 100);
  const concurrency = num(v.concurrency ?? 8, 1, 32);
  const maxTokens = num(v['max-tokens'] ?? 128, 1, Math.min(8192, context - 128));
  const timeoutMs = num(v['timeout-ms'] ?? 180_000, 100, 3_600_000);
  const h = createHash('sha256');
  for await (const block of createReadStream(v.gguf)) h.update(block);
  const ggufSha256 = h.digest('hex');
  const trials = [];
  const token = process.env.MISTL_BENCH_TOKEN;
  const run = async (width, round, firstRequest = false) => {
    const started = performance.now();
    const requests = await Promise.all(Array.from({ length: width }, async (_, slot) => {
      const prompt = workload(round, slot);
      return { promptSha256: sha(prompt), ...await completion(v.url, v.model, prompt, maxTokens, timeoutMs, token) };
    }));
    const wallMs = performance.now() - started;
    const tokensPerSec = requests.every(r => r.completionTokens !== null) ?
      timing(requests.reduce((s, r) => s + r.completionTokens, 0), wallMs) : null;
    trials.push({ width, firstRequest, wallMs, tokensPerSec, requests });
    await delay(100);
  };
  await run(1, -1, true);
  for (let round = 0; round < rounds; round++) await run(1, round);
  if (concurrency > 1) for (let round = 0; round < rounds; round++) await run(concurrency, rounds + round);
  return { protocol: 2, reasoningEffort, engine: v.engine, model: v.model, version: v.version, backend: v.backend,
    ggufSha256, context, device: v.device, threads, environment: v.environment,
    rounds, concurrency, maxTokens, hardware: { platform: platform(), arch: arch(), os: release(), cpu: cpus()[0]?.model,
      logicalCpus: cpus().length, ramBytes: totalmem() }, trials };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main(process.argv.slice(2)).then(r => console.log(JSON.stringify(r, null, 2))).catch(e => {
    console.error(e.message);
    process.exitCode = 1;
  });
}
