// Can the CPU speed of a model that is not downloaded be estimated from the
// recorded speed of another one on the same machine? Hypothesis: decoding reads
// all weights once per token, so tokens/s is inversely proportional to the size
// of the model file. The rule has no fitted parameter:
//   estimate(target) = benchmark(anchor) * bytes(anchor) / bytes(target)
// The estimate is compared with runs of the target in other rounds and other
// processes: the same benchmark, and a longer answer to an unrelated prompt
// through `mistl lm run`.
//   node scripts/eval-lm-speed-estimate.mjs --cache DIR --out FILE [--bin PATH]
//       [--rounds N] [--threads N] [--ctx N] [--burn N]   measure, then report
//   node scripts/eval-lm-speed-estimate.mjs --report FILE...            report
// Needs all catalog models and the CPU engine in --cache; it downloads nothing.
// --burn keeps N other threads busy. Output: CPU name, settings, load averages
// and rates; no paths or host name. GPU runs are out of scope.
//
// Set before measuring: a pair (anchor, target) is good enough to be shown as
// "~" if the median error is at most 15 % and the 90th percentile at most 25 %.
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import os, { tmpdir } from 'node:os';
import path from 'node:path';

const MEDIAN = 0.15, P90 = 0.25;
const opt = (name, fallback = null) => { const i = process.argv.indexOf(name); return i < 0 ? fallback : process.argv[i + 1]; };
const quantile = (list, q) => { const s = [...list].sort((a, b) => a - b); return s[Math.min(s.length - 1, Math.ceil(q * s.length) - 1)]; };
const percent = x => `${(100 * x).toFixed(1)}%`;

function measure() {
  const bin = path.resolve(opt('--bin', 'target/debug/mistl'));
  const cache = path.resolve(opt('--cache'));
  const threads = opt('--threads', '8'), ctx = opt('--ctx', '8192');
  const rounds = Number(opt('--rounds', '8')), burn = Number(opt('--burn', '0'));
  const root = mkdtempSync(path.join(tmpdir(), 'mistl-lm-estimate-'));
  const mistl = args => {
    const r = spawnSync(bin, ['--instance', 'estimate', '--state-dir', path.join(root, 'state'), '--no-tray', 'lm', '--offline', '--cache-dir', cache, ...args], { encoding: 'utf8', timeout: 600000, input: '' });
    assert.equal(r.status, 0, r.stderr);
    return r;
  };
  const busy = Array.from({ length: burn }, () => spawn(process.execPath, ['-e', 'for(;;);'], { stdio: 'ignore' }));
  try {
    const found = JSON.parse(mistl(['search', '--device', 'cpu', '--json']).stdout);
    const models = found.recommendation.candidates.filter(c => c.cached_hint)
      .map(c => ({ model: c.model, quantization: c.quantization, bytes: c.model_bytes })).sort((a, b) => a.bytes - b.bytes);
    assert(models.length > 1, 'at least two models are needed');
    const runs = [];
    let engine;
    for (let round = 0; round < rounds; round++) {
      for (let i = 0; i < models.length; i++) {
        const { model } = models[(i + round) % models.length]; // no model always runs first
        const load = os.loadavg()[0];
        const bench = JSON.parse(mistl(['--json', 'benchmark', model, '--ctx', ctx, '--threads', threads]).stdout);
        const run = mistl(['run', model, 'Write about 120 words on how a library lends books.', '--device', 'cpu', '--ctx', ctx, '--threads', threads, '--verbose']);
        const answer = run.stderr.match(/Prediction\s+(\d+) tokens, .*?([\d.]+) tokens\/s/);
        assert(answer, run.stderr);
        engine = bench.engine;
        const row = { round, model, load, benchmark: bench.median_decode_tokens_per_second, answer: Number(answer[2]), answer_tokens: Number(answer[1]) };
        runs.push(row);
        console.error(JSON.stringify(row));
      }
    }
    return { cpu: found.hardware.cpu_model, platform: found.hardware.platform, date: new Date().toISOString().slice(0, 10), engine, threads: Number(threads), ctx: Number(ctx), burn, models, runs };
  } finally {
    for (const child of busy) child.kill();
    rmSync(root, { recursive: true, force: true });
  }
}

/** Errors of estimates from `from` against measurements in `to`, other rounds only if they are the same file. */
function report(from, to, title) {
  console.log(`\n${title}`);
  console.log('| anchor -> target | vs benchmark: median / p90 / max | vs answer: median / p90 / max | bias | |');
  console.log('|---|---|---|---|---|');
  for (const a of from.models) for (const t of to.models) {
    const errors = kind => from.runs.filter(r => r.model === a.model).flatMap(x => to.runs
      .filter(y => y.model === t.model && (from !== to || y.round !== x.round))
      .map(y => x.benchmark * a.bytes / t.bytes / y[kind] - 1));
    const all = { benchmark: errors('benchmark'), answer: errors('answer') };
    const stats = kind => { const e = all[kind].map(Math.abs); return [quantile(e, 0.5), quantile(e, 0.9), Math.max(...e)]; };
    const good = ['benchmark', 'answer'].every(k => stats(k)[0] <= MEDIAN && stats(k)[1] <= P90);
    const bias = quantile([...all.benchmark, ...all.answer], 0.5);
    console.log(`| ${a.model} -> ${t.model}${a === t || a.model === t.model ? ' (repeat)' : ''} | ${stats('benchmark').map(percent).join(' / ')} | ${stats('answer').map(percent).join(' / ')} | ${bias > 0 ? '+' : ''}${percent(bias)} | ${good ? 'ok' : 'NOT GOOD ENOUGH'} |`);
  }
}

let data;
if (process.argv.includes('--report')) {
  data = process.argv.slice(process.argv.indexOf('--report') + 1).map(f => JSON.parse(readFileSync(f, 'utf8')));
} else {
  data = [measure()];
  if (opt('--out')) writeFileSync(opt('--out'), `${JSON.stringify(data[0])}\n`);
}
const label = d => `${d.cpu}, ${d.threads} threads, ctx ${d.ctx}${d.burn ? `, ${d.burn} other busy threads` : ''}`;
for (const d of data) {
  const loads = d.runs.map(r => r.load);
  report(d, d, `${label(d)} (load ${Math.min(...loads).toFixed(0)}-${Math.max(...loads).toFixed(0)}, ${d.runs.length / d.models.length} rounds)`);
}
