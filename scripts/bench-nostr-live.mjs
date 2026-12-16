#!/usr/bin/env node
// Compares live event delivery of the embedded Nostr relay: sending every event
// to every connection against the subscription index. Same seeds, variants
// interleaved. See docs/nostr-live-delivery.md.
//
//   node scripts/bench-nostr-live.mjs --out DIR [--reps 5] [--ws-reps 4] [--max-conns N]
//        [--bin TEST_BINARY] [--baseline-bin TEST_BINARY]
//   node scripts/bench-nostr-live.mjs --report FILE.jsonl|FILE.csv...
//   node scripts/bench-nostr-live.mjs --csv FILE.jsonl > FILE.csv
//
// --bin is a test binary built with the lab profile (built here if omitted).
// The real WebSocket part measures whatever relay a binary contains, so it needs
// --baseline-bin, built from a tree without the index, to have a comparison.
// Everything runs on loopback; Linux only.
import { execFileSync, spawnSync } from 'node:child_process';
import { mkdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { parseArgs } from 'node:util';

const { values: opt, positionals } = parseArgs({
  allowPositionals: true,
  options: {
    out: { type: 'string' },
    reps: { type: 'string', default: '5' },
    'ws-reps': { type: 'string', default: '4' },
    'max-conns': { type: 'string', default: '100000' },
    bin: { type: 'string' },
    'baseline-bin': { type: 'string' },
    report: { type: 'boolean', default: false },
    csv: { type: 'boolean', default: false },
  },
});

// conns, rooms, dist, closed events, open events/s, rotations per event, % with a generic filter
const MEM = [
  [1, 1, 'uniform', 400, 100, 0, 0],
  [10, 3, 'uniform', 400, 100, 0, 0],
  [10, 1, 'giant', 400, 100, 0, 0],
  [100, 10, 'uniform', 400, 100, 0, 0],
  [100, 10, 'uniform', 400, 100, 10, 0],
  [1000, 100, 'uniform', 200, 50, 0, 0],
  [1000, 100, 'zipf', 200, 50, 0, 0],
  [1000, 1, 'giant', 200, 50, 0, 0],
  [1000, 100, 'uniform', 200, 50, 10, 0],
  [10000, 1000, 'uniform', 100, 20, 0, 0],
  [10000, 1000, 'zipf', 100, 20, 0, 0],
  [10000, 1, 'giant', 60, 10, 0, 0],
  [10000, 1000, 'uniform', 100, 20, 10, 0],
  [10000, 1000, 'uniform', 100, 20, 0, 10],
  [100000, 10000, 'uniform', 30, 5, 0, 0],
  [100000, 10000, 'zipf', 30, 5, 0, 0],
  [100000, 1, 'giant', 20, 3, 0, 0],
];
// conns, rooms, dist, events/s, rotations/s, subscribers that never read
const WS = [
  [1, 1, 'uniform', 50, 0, 0],
  [10, 3, 'uniform', 50, 0, 0],
  [10, 1, 'giant', 50, 0, 0],
  [100, 10, 'uniform', 100, 0, 0],
  [100, 10, 'zipf', 100, 0, 0],
  [100, 1, 'giant', 100, 0, 0],
  [100, 10, 'uniform', 100, 50, 0],
  [100, 10, 'uniform', 100, 0, 4],
  [500, 50, 'uniform', 100, 0, 0],
];

const median = (values) => {
  const known = values.filter((v) => v != null).sort((a, b) => a - b);
  return known.length ? known[Math.floor(known.length / 2)] : null;
};
const show = (v) => (v == null ? '-' : v >= 100 ? Math.round(v).toLocaleString('en-US') : String(+v.toFixed(1)));

const jsonLines = (file) => readFileSync(file, 'utf8').split('\n').filter(Boolean).map((line) => JSON.parse(line));

const flatten = (row, prefix = '') => Object.entries(row).flatMap(([key, value]) =>
  Array.isArray(value) ? [[prefix + key, value.join(' ')]]
    : value && typeof value === 'object' ? flatten(value, `${prefix}${key}.`)
      : [[prefix + key, value]]);

// One column per field, nested names joined by a dot, empty for null. No value contains a comma.
function toCsv(file) {
  const rows = jsonLines(file).map((row) => Object.fromEntries(flatten(row)));
  const columns = [...new Set(rows.flatMap(Object.keys))].filter((c) => rows.some((row) => row[c] != null));
  return [columns, ...rows.map((row) => columns.map((c) => row[c] ?? ''))].map((line) => line.join(',')).join('\n');
}

function load(file) {
  if (!file.endsWith('.csv')) return jsonLines(file);
  const [header, ...lines] = readFileSync(file, 'utf8').trimEnd().split('\n').map((line) => line.split(','));
  return lines.map((line) => {
    const row = {};
    header.forEach((name, i) => {
      const path = name.split('.');
      const last = path.pop();
      const at = path.reduce((o, key) => (o[key] ??= {}), row);
      at[last] = line[i] === '' ? null : Number.isNaN(Number(line[i])) ? line[i] : Number(line[i]);
    });
    return row;
  });
}

function report(files) {
  const groups = new Map();
  for (const file of files) {
    for (const row of load(file)) {
      const scenario = [row.bench, row.phase, row.conns, row.dist === 'giant' ? 1 : row.rooms, row.dist,
        row.churn, row.fallback_pct, row.extra_subs, row.slow].join(' | ');
      if (!groups.has(scenario)) groups.set(scenario, new Map());
      const variants = groups.get(scenario);
      if (!variants.has(row.label)) variants.set(row.label, []);
      variants.get(row.label).push(row);
    }
  }
  console.log('| Bench | Phase | Connections | Rooms | Rooms filled | Rotations | Generic % | Extra subs | Stalled | Delivery | Runs | CPU µs/event | p50 µs | p95 µs | p99 µs | Lost | RSS MB |');
  console.log(`|${'---|'.repeat(17)}`);
  for (const [scenario, variants] of groups) {
    for (const [label, rows] of variants) {
      const at = (pick) => show(median(rows.map(pick)));
      console.log(`| ${scenario} | ${label} | ${rows.length} | ${at((r) => r.cpu_us_per_event)} | ${at((r) => r.latency_us.p50)} | ${at((r) => r.latency_us.p95)} | ${at((r) => r.latency_us.p99)} | ${rows.reduce((n, r) => n + r.lost, 0)} | ${at((r) => r.rss_after_connections_bytes / 1e6)} |`);
    }
  }
}

function build() {
  const out = execFileSync('cargo', ['test', '--locked', '--profile', 'lab', '--no-run', '-p', 'mistl',
    '--bin', 'mistl', '--message-format', 'json'], { maxBuffer: 1 << 30, stdio: ['ignore', 'pipe', 'inherit'] });
  return out.toString().split('\n').filter((line) => line.includes('"executable":"'))
    .map((line) => JSON.parse(line).executable).at(-1);
}

function run(bin, bench, out, env) {
  const result = spawnSync(bin, ['--ignored', '--exact', `nostr::bench::${bench}`, '--nocapture'], {
    env: { ...process.env, ...Object.fromEntries(Object.entries(env).map(([k, v]) => [k, String(v)])), NOSTR_BENCH_OUT: out },
    encoding: 'utf8',
    timeout: 300_000,
  });
  if (result.status !== 0) {
    process.exitCode = 1;
    console.error(`FAILED ${bench} ${JSON.stringify(env)}\n${result.stdout}\n${result.stderr}`);
  }
}

if (opt.csv) {
  console.log(toCsv(positionals[0]));
} else if (opt.report) {
  report(positionals);
} else {
  if (!opt.out) throw new Error('--out DIR is required');
  mkdirSync(opt.out, { recursive: true });
  const bin = opt.bin ?? build();
  const max = Number(opt['max-conns']);
  const files = ['mem.jsonl', 'ws.jsonl'].map((name) => join(opt.out, name));
  const seeds = { 4: 2, 5: 3 }; // repetitions 1-3 share a seed
  const ordered = (variants, rep) => (rep % 2 ? variants : variants.toReversed());
  const used = new Set();
  for (let rep = 1; rep <= Number(opt.reps); rep++) {
    for (const [CONNS, ROOMS, DIST, EVENTS, RATE, CHURN, FALLBACK_PCT] of MEM) {
      if (CONNS > max || (CONNS === 100000 && rep > 3)) continue;
      for (const ENGINE of ordered(['broadcast', 'indexed'], rep)) {
        run(bin, 'mem', files[0], { ENGINE, LABEL: ENGINE, CONNS, ROOMS, DIST, EVENTS, RATE, DURATION: 2, CHURN,
          FALLBACK_PCT, SEED: seeds[rep] ?? 1, REP: rep });
        used.add(files[0]);
      }
    }
  }
  const relays = [...(opt['baseline-bin'] ? [['broadcast', opt['baseline-bin']]] : []), ['indexed', bin]];
  for (let rep = 1; rep <= Number(opt['ws-reps']); rep++) {
    for (const [CONNS, ROOMS, DIST, RATE, CHURN, SLOW] of WS) {
      if (CONNS > max) continue;
      for (const [LABEL, relay] of ordered(relays, rep)) {
        run(relay, 'ws', files[1], { LABEL, CONNS, ROOMS, DIST, RATE, DURATION: 4, CHURN, SLOW,
          SEED: seeds[rep] ?? 1, REP: rep });
        used.add(files[1]);
      }
    }
  }
  report([...used]);
}
