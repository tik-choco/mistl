// How long does the CLI take to reach a daemon that was just started, and does it ever
// fail to? Isolated instances in a temporary directory with external connections OFF, so
// nothing leaves this machine. Linux. Procedure and results:
// docs/daemon-ready-2026-12-18.ja.md. Usage:
//   node scripts/test-daemon-ready.mjs [--bin [LABEL=]PATH]... [--cases LIST]
//     [--trials N] [--jobs N] [--limit SECS] [--json FILE]
// Cases, each one start of the daemon per trial:
//   start-clean  `mistl daemon start`, the one before ended with `mistl daemon stop`
//   start-stale  the same after a SIGTERM (a logout), which leaves daemon.json behind
//   stop-start   `mistl daemon stop` and at once `mistl daemon start`
//   run-clean    `mistl daemon run` (what starts at login) while `mistl daemon status` is
//   run-stale    asked at the same moment and then every 200 ms
//   once-stale   `daemon run` and a single `daemon status` at a random moment until shortly
//                after the daemon is up; then the CLI is asked again
// Outcomes: `ready`; `slow`, the limit passed but the daemon became reachable within the same
// time again; `lost`, the daemon runs, holds its lock and never becomes reachable; `exited`.
import { execFile, spawn } from 'node:child_process';
import { closeSync, mkdirSync, mkdtempSync, openSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { parseArgs } from 'node:util';

const { values: opt } = parseArgs({ options: {
  bin: { type: 'string', multiple: true, default: ['target/debug/mistl'] },
  cases: { type: 'string', default: 'start-clean,start-stale,stop-start,run-clean,run-stale,once-stale' },
  trials: { type: 'string', default: '20' }, jobs: { type: 'string', default: '1' },
  limit: { type: 'string', default: '15' }, json: { type: 'string' },
} });
if (process.platform !== 'linux') throw new Error('needs Linux');
const LIMIT = Number(opt.limit) * 1000;
const sleep = ms => new Promise(r => setTimeout(r, ms));
const now = () => performance.now();
const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !k.startsWith('MISTL')));
const used = new Set();
async function freePort() {
  for (;;) {
    const port = 20000 + Math.floor(Math.random() * 12000);
    if (used.has(port)) continue;
    used.add(port);
    const s = createServer();
    if (await new Promise(ok => s.once('error', () => ok(false)).listen(port, '127.0.0.1', () => ok(true)))) {
      await new Promise(r => s.close(r));
      return port;
    }
  }
}
const alive = pid => { try { return !/^State:\s+Z/m.test(readFileSync(`/proc/${pid}/status`, 'utf8')); } catch { return false; } };

class Instance {
  static async open(bin) {
    const it = new Instance();
    Object.assign(it, { bin, root: mkdtempSync(path.join(tmpdir(), 'mistl-ready-')) });
    const p = async () => `127.0.0.1:${await freePort()}`;
    const toml = `[update]\nauto_check = false\nauto_apply = false\n[ui]\nlisten = "${await p()}"\n[ai]\napi_listen = "${await p()}"\n`
      + `[web]\nenabled = false\nlisten = "${await p()}"\n[nostr]\nenabled = false\nlisten = "${await p()}"\n`;
    // The channel directory depends on how the binary was built.
    for (const channel of ['dev', 'beta', 'stable']) {
      const dir = path.join(it.root, channel, 'x');
      for (const d of ['config', 'data']) mkdirSync(path.join(dir, d), { recursive: true, mode: 0o700 });
      writeFileSync(path.join(dir, 'config/config.toml'), toml, { mode: 0o600 });
      writeFileSync(path.join(dir, 'data/network-state.json'), '{"schema":1,"enabled":false}\n');
      writeFileSync(path.join(dir, 'data/autostart-decided'), '');
    }
    it.data = path.join(it.root, JSON.parse((await it.cli('build-info')).out).channel, 'x/data');
    return it;
  }
  args(...rest) { return ['--state-dir', this.root, '--instance', 'x', '--no-tray', ...rest]; }
  cli(...args) {
    return new Promise(ok => execFile(this.bin, this.args(...args), { env: { ...env, HOME: this.root }, timeout: 45000 },
      (error, out, err) => ok({ ok: !error, out, err: err.trim().split('\n').at(-1) })));
  }
  async status() {
    const r = await this.cli('daemon', 'status');
    return r.ok ? { pid: JSON.parse(r.out).pid } : { error: r.err };
  }
  run() {
    const log = openSync(path.join(this.root, 'run.log'), 'a');
    const child = spawn(this.bin, this.args('daemon', 'run'), { env: { ...env, HOME: this.root }, stdio: ['ignore', log, log] });
    closeSync(log);
    return child.pid;
  }
  info() { try { return JSON.parse(readFileSync(path.join(this.data, 'daemon.json'), 'utf8')); } catch { return null; } }
  async gone(pid, ms = 20000) { for (const end = now() + ms; alive(pid) && now() < end;) await sleep(20); return !alive(pid); }
  /** End the daemon the way the case wants it. */
  async end(pid, how) {
    if (!pid || !alive(pid)) return;
    if (how === 'stop') await this.cli('daemon', 'stop'); else process.kill(pid, 'SIGTERM');
    if (!await this.gone(pid, how === 'stop' ? 20000 : 5000)) { process.kill(pid, 'SIGKILL'); await this.gone(pid); }
  }
}

/** The outcome for a daemon that the CLI did not reach in time. */
async function judge(it, pid) {
  if (!alive(pid)) return 'exited';
  for (const end = now() + LIMIT; now() < end; await sleep(200)) if ((await it.status()).pid === pid) return 'slow';
  return alive(pid) ? 'lost' : 'exited';
}

async function trial(it, kind, state) {
  const row = {};
  const errors = {};
  const note = e => { errors[e] = (errors[e] ?? 0) + 1; };
  const warm = it.pid = await started(it);
  if (kind === 'stop') await it.cli('daemon', 'stop'); else await it.end(warm, state === 'stale' ? 'term' : 'stop');
  row.stale = it.info() !== null;
  const began = now();
  if (kind === 'start' || kind === 'stop') {
    const r = await it.cli('daemon', 'start');
    row.ms = Math.round(now() - began);
    it.pid = r.ok ? JSON.parse(r.out.slice(0, r.out.lastIndexOf('}') + 1)).pid : Number(r.err.match(/pid (\d+)/)?.[1]);
    if (!r.ok) note(r.err.replace(/pid \d+/, 'pid N').replace(it.root, 'ROOT'));
    row.outcome = r.ok ? 'ready' : await judge(it, it.pid);
  } else {
    const pid = it.pid = it.run();
    // When the daemon published its port, seen without the CLI.
    const published = (async () => {
      for (; now() < began + LIMIT; await sleep(1)) if (it.info()?.pid === pid) { row.published_ms = Math.round(now() - began); return; }
    })();
    if (kind === 'once') {
      await sleep(Math.random() * (it.usual ?? 100) * 1.2);
      const s = await it.status();
      if (s.error) note(s.error);
      await Promise.race([published, sleep(3000)]);
      await sleep(200);
    }
    for (;;) {
      const s = await it.status();
      if (s.pid === pid) { row.ms = Math.round(now() - began); row.outcome = 'ready'; break; }
      note(s.error ?? 'another daemon answered');
      if (now() - began > LIMIT) { row.outcome = await judge(it, pid); break; }
      await sleep(200);
    }
    await published;
    if (row.published_ms) it.usual = row.published_ms;
  }
  if (row.outcome !== 'ready') { row.discovery_file = it.info() !== null; delete row.ms; }
  row.errors = errors;
  return row;
}
/** A reachable daemon to begin with. */
async function started(it) {
  if (it.pid && alive(it.pid) && (await it.status()).pid === it.pid) return it.pid;
  if (it.pid) await it.end(it.pid, 'term');
  for (let i = 0; i < 5; i++) {
    const r = await it.cli('daemon', 'start');
    const pid = (await it.status()).pid;
    if (pid) return pid;
    const left = Number(r.err.match(/pid (\d+)/)?.[1]);
    if (left) await it.end(left, 'term');
  }
  throw new Error('no daemon to begin with');
}

const builds = opt.bin.map(b => { const [, label = 'mistl', p] = b.match(/^(?:([^=/]*)=)?(.*)$/); return { label, bin: path.resolve(p) }; });
const rows = [];
for (const { label, bin } of builds) for (const name of opt.cases.split(',')) {
  const [kind, state] = name.split('-');
  let left = Number(opt.trials);
  await Promise.all(Array.from({ length: Number(opt.jobs) }, async () => {
    const it = await Instance.open(bin);
    try {
      while (left-- > 0) rows.push({ build: label, case: name, jobs: Number(opt.jobs), ...await trial(it, kind, state) });
    } finally {
      await it.end(it.pid, 'term');
      rmSync(it.root, { recursive: true, force: true });
    }
  }));
  const of = rows.filter(r => r.build === label && r.case === name);
  const spread = key => { const v = of.map(r => r[key]).filter(x => x !== undefined).sort((a, b) => a - b); return v.length ? [0, 0.5, 0.95, 1].map(q => v[Math.min(v.length - 1, Math.floor(q * v.length))]).join(' / ') : '-'; };
  const count = o => of.filter(r => r.outcome === o).length;
  const said = {};
  for (const r of of) for (const [e, n] of Object.entries(r.errors)) said[e] = (said[e] ?? 0) + n;
  console.log(`${label} ${name} jobs=${opt.jobs}: ready ${count('ready')}/${of.length}, ms min/median/p95/max ${spread('ms')}; published ${spread('published_ms')}; slow ${count('slow')}, lost ${count('lost')}, exited ${count('exited')}; stale file before ${of.filter(r => r.stale).length}; ${JSON.stringify(said)}`);
}
if (opt.json) writeFileSync(opt.json, rows.map(r => JSON.stringify(r) + '\n').join(''));
process.exitCode = rows.every(r => r.outcome === 'ready') ? 0 : 1;
