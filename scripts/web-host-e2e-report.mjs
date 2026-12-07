// Bookkeeping for scripts/test-web-host-e2e.mjs: per-trial stage results,
// timings and the JSON summary. No I/O, so scripts/test-web-host-e2e-report.mjs
// checks it offline.
//
// A trial runs the stages in order and stops at the first failure. Failed
// trials are kept in the report with the stage they stopped at; stages after
// it are listed as not run. Timing statistics use only stages that passed,
// but every trial counts toward the pass/fail totals.

// Stage order. Prefixes: a = publisher, b = first player, c = later player.
export const STAGES = [
  'daemons_up', // three isolated daemons, each with its own gateway port
  'network_on', // all three restarted with the network on
  'a_publish', // A: mistl upload
  'b_record', // B: the signed record arrived (confirmation page shown)
  'b_install', // B: confirmed on that page; every file downloaded and pinned
  'b_first_response', // B: the game's index.html served by B's gateway
  'b_files_match', // B: every file byte-identical to the source folder
  'a_stop', // A stopped and confirmed down
  'c_record',
  'c_install',
  'c_first_response',
  'c_files_match', // with A down, so C's copy came from B
  'b_stop', // B stopped too, so nothing else is left to serve C
  'c_offline_restart', // C restarted with the network off
  'c_offline_files_match', // C serves the same files from its local copy
];

export function newTrial(index, now = Date.now()) {
  return {
    index,
    started_at: new Date(now).toISOString(),
    finished_at: null,
    ok: null,
    failed_stage: null,
    error: null,
    stages: [],
    not_run: [],
  };
}

// Strip what must not end up in a shared report: login tokens, IP
// addresses, and the local temp path of the isolated instances.
export function redact(text, { tempRoot = null } = {}) {
  let out = String(text);
  if (tempRoot) out = out.split(tempRoot).join('<tmp>');
  return out
    .replace(/token=[^\s&"']+/g, 'token=***')
    .replace(/(?<![\w.])(?:\d{1,3}\.){3}\d{1,3}(?![\w.])/g, ip => (ip.startsWith('127.') ? ip : '<ip>'))
    .replace(/(?<![\w:])(?:[0-9a-f]{0,4}:){2,7}[0-9a-f]{0,4}(?![\w:])/gi, m => (looksLikeIpv6(m) ? '<ip>' : m));
}

// Full 8-group addresses, or `::`-compressed ones with at least two groups.
// Keeps `::1` (loopback) and short colon runs such as clock times.
function looksLikeIpv6(m) {
  const groups = m.split(':');
  const filled = groups.filter(Boolean);
  if (m.includes('::')) return m !== '::1' && filled.length >= 2;
  return groups.length === 8 && filled.length === 8;
}

// Run one stage. `fn` may return `{ metrics: { name: ms, ... }, ...data }`.
// Throws the stage's error after recording it, so the caller stops there.
export async function runStage(trial, name, fn, { clock = Date.now, tempRoot = null } = {}) {
  if (!STAGES.includes(name)) throw new Error(`unknown stage ${name}`);
  if (trial.failed_stage !== null) throw new Error(`trial already failed at ${trial.failed_stage}`);
  const start = clock();
  try {
    const result = await fn();
    const stage = { name, ok: true, ms: clock() - start };
    if (result && typeof result === 'object') {
      const { metrics, ...data } = result;
      if (metrics && typeof metrics === 'object') stage.metrics = roundMetrics(metrics);
      if (Object.keys(data).length) stage.data = data;
    }
    trial.stages.push(stage);
    return result;
  } catch (error) {
    const message = redact(error && error.message ? error.message : String(error), { tempRoot });
    trial.stages.push({ name, ok: false, ms: clock() - start, error: message });
    trial.failed_stage = name;
    trial.error = message;
    throw error;
  }
}

function roundMetrics(metrics) {
  const out = {};
  for (const [k, v] of Object.entries(metrics)) {
    if (typeof v === 'number' && Number.isFinite(v)) out[k] = Math.round(v);
  }
  return out;
}

// Close a trial: ok only when every stage ran and passed.
export function finishTrial(trial, now = Date.now()) {
  const ran = new Set(trial.stages.map(s => s.name));
  trial.not_run = STAGES.filter(s => !ran.has(s));
  trial.ok = trial.failed_stage === null && trial.not_run.length === 0 && trial.stages.every(s => s.ok);
  if (!trial.ok && trial.failed_stage === null) {
    trial.failed_stage = trial.not_run[0] ?? null;
    trial.error ??= 'stopped before this stage ran';
  }
  trial.finished_at = new Date(now).toISOString();
  return trial;
}

function stats(values) {
  const sorted = [...values].sort((a, b) => a - b);
  const n = sorted.length;
  const mid = Math.floor(n / 2);
  const median = n % 2 ? sorted[mid] : Math.round((sorted[mid - 1] + sorted[mid]) / 2);
  return { n, min: sorted[0], median, max: sorted[n - 1] };
}

// The report: meta, totals, where failed trials stopped, timing stats
// (stage durations as `<stage>.ms`, stage metrics as `<stage>.<metric>`),
// and every trial in full.
export function summarize(trials, meta = {}) {
  const failedAt = {};
  const samples = new Map();
  const add = (key, value) => {
    if (!samples.has(key)) samples.set(key, []);
    samples.get(key).push(value);
  };
  for (const trial of trials) {
    if (!trial.ok) {
      const stage = trial.failed_stage ?? 'unknown';
      failedAt[stage] = (failedAt[stage] ?? 0) + 1;
    }
    for (const stage of trial.stages) {
      if (!stage.ok) continue;
      add(`${stage.name}.ms`, stage.ms);
      for (const [k, v] of Object.entries(stage.metrics ?? {})) add(`${stage.name}.${k}`, v);
    }
  }
  const timings = {};
  for (const key of [...samples.keys()].sort()) timings[key] = stats(samples.get(key));
  const passed = trials.filter(t => t.ok).length;
  return {
    ...meta,
    stages: STAGES,
    totals: { trials: trials.length, passed, failed: trials.length - passed },
    failed_at: failedAt,
    timings_ms: timings,
    trials,
  };
}
