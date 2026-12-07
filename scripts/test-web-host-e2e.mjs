// Live end-to-end check of MISTL Web Hosting with three isolated daemons on
// ONE machine:
//   A (publisher)    publishes a static game with `mistl upload`.
//   B (first player) opens it through B's gateway: the signed record
//                    arrives, B confirms on the gateway's own page (the same
//                    one-time-token form a browser submits), and every file
//                    downloads.
//   A is stopped and confirmed down.
//   C (later player) opens it the same way. A is down, so C's copy came
//                    from B; the files are compared byte for byte.
//   B is stopped, C is restarted with the network off, and C serves the
//                    same files again from its local copy.
//
// Isolation: every daemon runs with `--state-dir <tmp> --instance <name>
// --no-tray`, so it has its own identity, config, storage and gateway port
// (checked to differ). Nothing outside the temp directory is written; the
// site folder is only read. Only daemons this script started are stopped,
// and only its own temp directories are removed. No `--trust`: consent goes
// through the gateway's confirmation form. Peers find each other through
// the normal signaling path, so the machine needs network access.
//
// A run on one machine shares one network and one clock. It does not stand
// in for separate PCs or networks (see docs/web-playtest.md).
//
// Usage:
//   node scripts/test-web-host-e2e.mjs [--bin target/debug/mistl]
//        [--site examples/lantern-paths/site] [--runs 1] [--out report.json]
// Prints one JSON report on stdout (progress goes to stderr) and exits 0
// only when every trial passed. Failed trials stay in the report, with the
// stage where they stopped.
import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import { finishTrial, newTrial, redact, runStage, summarize } from './web-host-e2e-report.mjs';

const TEMP_PREFIX = 'mistl-web-e2e-';
const DAEMON_UP_TIMEOUT = 30_000;
const RESTART_TIMEOUT = 60_000;
const RECORD_TIMEOUT = 240_000; // peers must first meet through signaling
const INSTALL_TIMEOUT = 180_000;
const INSTALL_RETRIES = 2; // like pressing Retry on the progress page
const STOP_TIMEOUT = 20_000;

// ---- Arguments ----

function parseArgs(argv) {
  const exe = process.platform === 'win32' ? '.exe' : '';
  const opts = { bin: `target/debug/mistl${exe}`, site: 'examples/lantern-paths/site', runs: 1, out: null };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    const value = () => {
      if (i + 1 >= argv.length) throw new Error(`${arg} needs a value`);
      return argv[++i];
    };
    if (arg === '--bin') opts.bin = value();
    else if (arg === '--site') opts.site = value();
    else if (arg === '--runs') opts.runs = Number(value());
    else if (arg === '--out') opts.out = value();
    else if (arg === '-h' || arg === '--help') {
      process.stderr.write('usage: node scripts/test-web-host-e2e.mjs [--bin PATH] [--site DIR] [--runs N] [--out FILE]\n');
      process.exit(0);
    } else throw new Error(`unknown argument ${arg}`);
  }
  if (!Number.isInteger(opts.runs) || opts.runs < 1 || opts.runs > 50) throw new Error('--runs must be 1..50');
  opts.bin = path.resolve(opts.bin);
  opts.site = path.resolve(opts.site);
  return opts;
}

const opts = parseArgs(process.argv.slice(2));
const sleep = ms => new Promise(r => setTimeout(r, ms));
const t0 = Date.now();
const log = msg => process.stderr.write(`[${((Date.now() - t0) / 1000).toFixed(1)}s] ${msg}\n`);
const sha256 = data => createHash('sha256').update(data).digest('hex');

// An error that ends a wait at once instead of being retried.
class Fatal extends Error {}

async function waitFor(what, fn, ms, every = 500) {
  const deadline = Date.now() + ms;
  let last;
  while (Date.now() < deadline) {
    try {
      const v = await fn();
      if (v) return v;
    } catch (e) {
      if (e instanceof Fatal) throw e;
      last = e;
    }
    await sleep(every);
  }
  throw new Error(`timed out after ${Math.round(ms / 1000)}s waiting for ${what}${last ? ` (last: ${last.message})` : ''}`);
}

// The files `mistl upload` publishes: dot-entries are skipped (except
// `.well-known`) and symlinks are never followed.
function listSite(dir) {
  const files = new Map();
  const walk = (abs, prefix) => {
    const entries = readdirSync(abs, { withFileTypes: true }).sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
    for (const entry of entries) {
      if (entry.name.startsWith('.') && entry.name !== '.well-known') continue;
      if (entry.isSymbolicLink()) continue;
      const rel = prefix ? `${prefix}/${entry.name}` : entry.name;
      const p = path.join(abs, entry.name);
      if (entry.isDirectory()) walk(p, rel);
      else if (entry.isFile()) {
        const data = readFileSync(p);
        files.set(rel, { size: data.length, sha256: sha256(data) });
      }
    }
  };
  walk(dir, '');
  return files;
}

// ---- One isolated daemon ----

class Instance {
  constructor(root, name, role) {
    this.root = root;
    this.name = name;
    this.role = role;
    this.pid = null; // latest daemon pid this instance reported
    this.stoppedPid = null;
    this.started = false;
    this.port = null;
  }

  args(rest) {
    return ['--state-dir', this.root, '--instance', this.name, '--no-tray', ...rest];
  }

  cli(rest, timeout = 30_000) {
    const r = spawnSync(opts.bin, this.args(rest), { encoding: 'utf8', windowsHide: true, timeout });
    if (r.status !== 0) {
      const why = (r.stderr || r.stdout || String(r.error || `exit ${r.status}`)).trim();
      throw new Error(`${this.role}: mistl ${rest.join(' ')}: ${redact(why, { tempRoot: this.root })}`);
    }
    try {
      return JSON.parse(r.stdout);
    } catch {
      throw new Error(`${this.role}: mistl ${rest.join(' ')} printed no JSON`);
    }
  }

  start() {
    // A release build registers itself to start at login on its first run.
    if (!this.started) {
      const r = spawnSync(opts.bin, this.args(['autostart', 'disable']), { encoding: 'utf8', windowsHide: true, timeout: 30_000 });
      if (r.status !== 0) throw new Error(`${this.role}: mistl autostart disable failed`);
    }
    const child = spawn(opts.bin, this.args(['daemon', 'run']), { windowsHide: true, stdio: 'ignore' });
    child.on('error', () => {});
    child.unref();
    if (child.pid) this.pid = child.pid;
    this.started = true;
  }

  status() {
    const s = this.cli(['daemon', 'status']);
    if (s.pid) this.pid = s.pid;
    return s;
  }

  webStatus() {
    const w = this.cli(['web', 'status', '--json']);
    const port = Number(String(w.listen || '').split(':').pop());
    if (!Number.isInteger(port) || port <= 0) throw new Error(`${this.role}: no gateway port in web status`);
    this.port = port;
    return w;
  }

  async setNetwork(on) {
    const before = this.status().pid;
    const r = this.cli(['network', on ? 'on' : 'off']);
    const want = on ? 'on' : 'off';
    if (r.state !== 'restarting' && r.state !== want) throw new Error(`${this.role}: network ${want} returned state ${r.state}`);
    return waitFor(`${this.role} restart with network ${want}`, () => {
      const s = this.status();
      return (r.state === 'restarting' ? s.pid !== before : true) && s.network?.state === want ? s : null;
    }, RESTART_TIMEOUT, 500);
  }

  // Stop this daemon and confirm it is gone: its pid has exited, its IPC
  // no longer answers, and its gateway port refuses connections.
  async stop() {
    const pid = this.status().pid;
    this.cli(['daemon', 'stop'], 15_000);
    await waitExit(pid, STOP_TIMEOUT);
    this.stoppedPid = pid;
    const down = await this.confirmDown();
    return { pid_exited: true, ...down };
  }

  // The last stopped daemon is still gone: pid exited, IPC silent, gateway
  // port closed. Throws otherwise.
  async confirmDown() {
    if (this.stoppedPid !== null && alive(this.stoppedPid)) throw new Error(`${this.role}: daemon process is running`);
    let answers = true;
    try {
      this.cli(['daemon', 'status'], 10_000);
    } catch {
      answers = false;
    }
    if (answers) throw new Error(`${this.role}: daemon answers again`);
    if (this.port !== null && (await tcpOpen(this.port))) throw new Error(`${this.role}: gateway port accepts connections`);
    return { ipc_down: true, gateway_refused: this.port !== null };
  }
}

const alive = pid => {
  try {
    process.kill(pid, 0);
    return true;
  } catch (e) {
    return e.code === 'EPERM';
  }
};

async function waitExit(pid, ms) {
  const deadline = Date.now() + ms;
  while (Date.now() < deadline) {
    if (!alive(pid)) return;
    await sleep(100);
  }
  throw new Error(`process ${pid} did not exit within ${ms / 1000}s`);
}

function tcpOpen(port) {
  return new Promise(resolve => {
    const socket = net.connect({ host: '127.0.0.1', port });
    const done = open => {
      socket.destroy();
      resolve(open);
    };
    socket.setTimeout(2000, () => done(false));
    socket.once('connect', () => done(true));
    socket.once('error', () => done(false));
  });
}

// ---- Gateway HTTP (Host header names the site; the socket goes to loopback) ----

function request(port, host, target, { method = 'GET', headers = {}, body = null, timeout = 30_000 } = {}) {
  return new Promise((resolve, reject) => {
    const started = performance.now();
    const req = http.request({ host: '127.0.0.1', port, path: target, method, agent: false, headers: { host, ...headers } }, res => {
      const headersMs = performance.now() - started;
      const chunks = [];
      res.on('data', c => chunks.push(c));
      res.on('end', () => resolve({ status: res.statusCode, headers: res.headers, body: Buffer.concat(chunks), headersMs, ms: performance.now() - started }));
      res.on('error', reject);
    });
    req.setTimeout(timeout, () => req.destroy(new Error(`${method} ${target} timed out`)));
    req.on('error', reject);
    req.end(body ?? undefined);
  });
}

const DOCUMENT = { 'sec-fetch-dest': 'document', 'sec-fetch-mode': 'navigate', 'accept-language': 'en' };
const SUBRESOURCE = { 'sec-fetch-dest': 'empty', 'sec-fetch-mode': 'cors', 'accept-encoding': 'br, gzip' };
const filePath = rel => `/${rel.split('/').map(encodeURIComponent).join('/')}`;

async function compareFiles(port, host, files) {
  const mismatched = [];
  let bytes = 0;
  for (const [rel, want] of files) {
    const r = await request(port, host, filePath(rel), { headers: SUBRESOURCE });
    bytes += r.body.length;
    if (r.status !== 200 || r.body.length !== want.size || sha256(r.body) !== want.sha256) {
      mismatched.push(`${rel} (HTTP ${r.status}, ${r.body.length} bytes)`);
    }
  }
  const root = await request(port, host, '/', { headers: DOCUMENT });
  const entry = files.get('index.html');
  if (root.status !== 200 || sha256(root.body) !== entry?.sha256) mismatched.push(`/ (HTTP ${root.status})`);
  if (mismatched.length) throw new Error(`files differ from the source folder: ${mismatched.join(', ')}`);
  return { files: files.size, bytes };
}

// One player's first visit, as a browser would do it: load the page until
// the confirmation page appears, confirm with its one-time token, wait for
// the install, then load the game. `afterMatch` adds checks (and data) to
// the files-match stage.
async function firstVisit(trial, who, player, site, publisherDid, files, stageOpts, afterMatch = async () => ({})) {
  const host = `${site}.localhost:${player.port}`;
  const origin = `http://${host}`;
  const visitStart = Date.now();
  let nonce = null;

  await runStage(trial, `${who}_record`, async () => {
    const page = await waitFor(`${player.role}: confirmation page`, async () => {
      const r = await request(player.port, host, '/', { headers: DOCUMENT });
      const html = r.body.toString('utf8');
      if (r.status === 200 && html.includes('/.mistl/allow')) return html;
      if (r.status === 200) throw new Fatal('the gateway skipped the confirmation page for a site nobody had confirmed');
      return null; // 404 "Looking for this site…": no peer answered yet
    }, RECORD_TIMEOUT, 1000);
    if (!page.includes(publisherDid)) throw new Error('the confirmation page does not show the publisher DID');
    nonce = /name="nonce" value="([0-9a-f]+)"/.exec(page)?.[1];
    if (!nonce) throw new Error('no confirmation token on the page');
    return { metrics: { record_ms: Date.now() - visitStart } };
  }, stageOpts);

  await runStage(trial, `${who}_install`, async () => {
    const confirmedAt = Date.now();
    const form = `nonce=${nonce}`;
    const r = await request(player.port, host, '/.mistl/allow', {
      method: 'POST',
      body: form,
      headers: {
        origin,
        'content-type': 'application/x-www-form-urlencoded',
        'content-length': String(Buffer.byteLength(form)),
        'sec-fetch-site': 'same-origin',
        'sec-fetch-dest': 'document',
      },
    });
    if (r.status !== 303) throw new Error(`confirmation was refused (HTTP ${r.status})`);
    const failures = [];
    for (let attempt = 0; ; attempt++) {
      try {
        const st = await waitFor(`${player.role}: install`, async () => {
          const s = JSON.parse((await request(player.port, host, '/.mistl/status', { headers: SUBRESOURCE })).body);
          if (s.state === 'failed') throw new Fatal(`install failed: ${s.error}`);
          return s.state === 'ready' ? s : null;
        }, INSTALL_TIMEOUT, 500);
        return { metrics: { install_ms: Date.now() - confirmedAt }, bytes: st.total_bytes, retries: attempt, failures };
      } catch (e) {
        if (!(e instanceof Fatal) || attempt >= INSTALL_RETRIES) {
          e.message = failures.length ? `${e.message}; earlier attempts: ${failures.join('; ')}` : e.message;
          throw e;
        }
        failures.push(e.message);
        // Reloading the page restarts a failed install, as the Retry link does.
        await request(player.port, host, '/', { headers: DOCUMENT });
      }
    }
  }, stageOpts);

  await runStage(trial, `${who}_first_response`, async () => {
    const r = await request(player.port, host, '/', { headers: DOCUMENT });
    if (r.status !== 200) throw new Error(`the game page returned HTTP ${r.status}`);
    if (sha256(r.body) !== files.get('index.html').sha256) throw new Error('the game page differs from index.html');
    return { metrics: { first_response_ms: Date.now() - visitStart, response_headers_ms: r.headersMs } };
  }, stageOpts);

  await runStage(trial, `${who}_files_match`, async () => {
    const matched = await compareFiles(player.port, host, files);
    return { ...matched, ...(await afterMatch()) };
  }, stageOpts);
}

// ---- One trial ----

let current = null; // { root, instances } for cleanup on Ctrl-C

async function trialRun(index, files) {
  const root = mkdtempSync(path.join(tmpdir(), TEMP_PREFIX));
  const a = new Instance(root, 'web-a', 'A');
  const b = new Instance(root, 'web-b', 'B');
  const c = new Instance(root, 'web-c', 'C');
  const all = [a, b, c];
  current = { root, instances: all };
  const trial = newTrial(index);
  const stageOpts = { tempRoot: root };
  log(`trial ${index}: state in ${root}`);
  try {
    await runStage(trial, 'daemons_up', async () => {
      for (const n of all) n.start();
      for (const n of all) await waitFor(`${n.role} daemon`, () => n.status(), DAEMON_UP_TIMEOUT, 300);
      for (const n of all) n.webStatus();
      const ports = new Set(all.map(n => n.port));
      if (ports.size !== all.length) throw new Error('two instances share a gateway port');
      const build = a.status().build ?? {};
      return { build: { channel: build.channel ?? null, commit: build.commit ?? null } };
    }, stageOpts);
    log('daemons up, separate gateway ports');

    await runStage(trial, 'network_on', async () => {
      for (const n of all) await n.setNetwork(true);
      for (const n of all) n.webStatus();
    }, stageOpts);
    log('network on for A, B and C');

    let published;
    await runStage(trial, 'a_publish', async () => {
      published = a.cli(['upload', opts.site, '--json'], 180_000);
      if (!published.site || !published.did) throw new Error('upload printed no site id');
      if (published.files !== files.size) throw new Error(`published ${published.files} files, the folder has ${files.size}`);
      if (published.announced !== true) throw new Error('the record was not announced (network off?)');
      return { name: published.name, files: published.files, bytes: published.size };
    }, stageOpts);
    log(`A published ${published.name} (${published.files} files)`);

    await firstVisit(trial, 'b', b, published.site, published.did, files, stageOpts);
    log('B installed the site and every file matches');

    await runStage(trial, 'a_stop', () => a.stop(), stageOpts);
    log('A stopped');

    // C's copy can only have come from B if A stayed down the whole time:
    // check again once C has every file.
    await firstVisit(trial, 'c', c, published.site, published.did, files, stageOpts, async () => {
      await a.confirmDown();
      return { source: 'B (A down since a_stop, checked again after the install)' };
    });
    log('C installed the site from B while A was down');

    await runStage(trial, 'b_stop', () => b.stop(), stageOpts);
    log('B stopped');

    let offlineAt;
    await runStage(trial, 'c_offline_restart', async () => {
      await c.setNetwork(false);
      offlineAt = Date.now();
      const w = c.webStatus();
      if (w.network !== false) throw new Error('web status still reports the network on');
      if (w.room_joined === true) throw new Error('still joined to the web room');
      return { network: 'off' };
    }, stageOpts);
    log('C restarted with the network off');

    await runStage(trial, 'c_offline_files_match', async () => {
      const host = `${published.site}.localhost:${c.port}`;
      const first = await waitFor('C gateway after restart', async () => {
        const r = await request(c.port, host, '/', { headers: DOCUMENT });
        return r.status === 200 ? r : null;
      }, 30_000, 300);
      const firstMs = Date.now() - offlineAt;
      if (sha256(first.body) !== files.get('index.html').sha256) throw new Error('the offline game page differs from index.html');
      const matched = await compareFiles(c.port, host, files);
      return { metrics: { first_response_ms: firstMs, response_headers_ms: first.headersMs }, ...matched };
    }, stageOpts);
    log(`trial ${index}: all stages passed`);
  } catch (e) {
    log(`trial ${index}: stopped at ${trial.failed_stage ?? 'setup'}: ${redact(e.message, { tempRoot: root })}`);
  } finally {
    await cleanup(current);
    current = null;
    finishTrial(trial);
  }
  return trial;
}

// Stop only the daemons this trial started, then remove only its own temp
// directory (it must be directly in the temp dir and carry our prefix).
async function cleanup(state) {
  if (!state) return;
  let leftover = false;
  for (const n of state.instances) {
    if (!n.started) continue;
    // A daemon caught mid-restart may come back once; stop it again.
    for (let round = 0; round < 3; round++) {
      let pid;
      try {
        pid = n.status().pid;
      } catch {
        break; // not answering: stopped
      }
      try {
        n.cli(['daemon', 'stop'], 15_000);
        await waitExit(pid, 10_000);
      } catch {
        // Signal only a pid this instance's own daemon just reported, and
        // only while that daemon still answers with it.
        let ours = false;
        try {
          ours = n.status().pid === pid;
        } catch {
          // Gone in the meantime.
        }
        if (ours) {
          try {
            process.kill(pid, 'SIGTERM');
            await waitExit(pid, 5_000);
          } catch {
            // Reported below.
          }
        }
      }
    }
    try {
      n.status();
      leftover = true;
      log(`warning: instance ${n.name} still runs; stop it with: mistl --state-dir ${state.root} --instance ${n.name} daemon stop`);
    } catch {
      // Stopped.
    }
  }
  if (leftover) {
    log(`warning: keeping ${state.root} because a daemon still uses it`);
    return;
  }
  const root = path.resolve(state.root);
  if (path.dirname(root) === path.resolve(tmpdir()) && path.basename(root).startsWith(TEMP_PREFIX) && existsSync(root)) {
    try {
      rmSync(root, { recursive: true, force: true });
    } catch (e) {
      log(`warning: could not remove ${root}: ${e.message}`);
    }
  }
}

// ---- Main ----

for (const signal of ['SIGINT', 'SIGTERM']) {
  process.once(signal, () => {
    log(`${signal}: cleaning up`);
    cleanup(current).finally(() => process.exit(130));
  });
}

if (!existsSync(opts.bin)) throw new Error(`mistl binary not found: ${opts.bin} (build it, or pass --bin)`);
if (!statSync(opts.site).isDirectory()) throw new Error(`not a folder: ${opts.site}`);
const files = listSite(opts.site);
if (!files.has('index.html')) throw new Error(`${opts.site} has no index.html`);

const trials = [];
for (let i = 1; i <= opts.runs; i++) trials.push(await trialRun(i, files));

const report = summarize(trials, {
  tool: 'test-web-host-e2e',
  scope: 'one machine, three isolated instances on one network; not a result for separate PCs or networks',
  site: { folder: path.basename(path.dirname(opts.site)) + '/' + path.basename(opts.site), files: files.size, bytes: [...files.values()].reduce((n, f) => n + f.size, 0) },
  environment: { os: process.platform, arch: process.arch, node: process.version },
});
const json = JSON.stringify(report, null, 2);
if (opts.out) writeFileSync(opts.out, `${json}\n`);
process.stdout.write(`${json}\n`);
// exitCode rather than exit(), so a piped stdout is flushed first.
process.exitCode = report.totals.failed === 0 ? 0 : 1;
