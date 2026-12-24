// Periodic cross-version check, separate from offline cargo test checks.
// Linux/macOS, Node >= 20, curl for cache misses, and a stable build:
//   MISTL_BUILD_CHANNEL=stable cargo build --profile lab --bin mistl
//   just test-compat-e2e [--new PATH] [--old TAG=PATH ...] [--cache DIR]
//     [--cases cli,http,mcp,upgrade,downgrade,backup,p2p] [--out DIR] [--strict] [--p2p]
//   just test-compat-e2e --list
// Defaults: target/lab/mistl, all pinned releases, all cases, and
// $TMPDIR/mistl-compat-cache. --old selects only the supplied tags. The bundled
// pins cover Linux x86_64. Once cached, only --p2p needs external connections.
// Reports default to out/ under the printed temporary root. Daemon state is
// removed after shutdown. --cases downgrade also runs the migration setup.
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import {
  chmodSync, copyFileSync, existsSync, linkSync, mkdirSync, mkdtempSync,
  readFileSync, readdirSync, rmSync, writeFileSync,
} from 'node:fs';
import { createInterface } from 'node:readline';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { setImmediate as tick, setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { isDeepStrictEqual, parseArgs } from 'node:util';

const repo = fileURLToPath(new URL('..', import.meta.url));
const cases = {
  cli: 'Cross-version CLI reads and writes, both directions',
  http: 'Old dashboard, Service API and OpenAI-compatible GET requests',
  mcp: 'Cross-version stdio initialize and tools/list, both directions',
  upgrade: 'Read state created by the old daemon and measure file changes',
  downgrade: 'Reopen the migrated state with the old daemon',
  backup: 'Transfer an encrypted identity envelope, both directions',
  p2p: 'Exchange DMs over public signaling (requires --p2p)',
};
const stableBuild = 'MISTL_BUILD_CHANNEL=stable cargo build --profile lab --bin mistl';
const t0 = Date.now();
const log = message => console.log('[' + ((Date.now() - t0) / 1000).toFixed(1) + 's] ' + message);
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const readJson = file => JSON.parse(readFileSync(file, 'utf8'));
// Set once the temporary root exists, so reports carry no local paths.
let redactRoot = null;
const redact = value => (redactRoot ? value.replaceAll(redactRoot, '$ROOT') : value)
  .replace(/(\btoken=)[^\s&#"'<>]+/gi, '$1***')
  .replace(/(\bmistl_session_\d+=)[^\s;"']+/g, '$1***')
  .replace(/\bmst_[A-Za-z0-9_-]+/g, 'mst_***')
  .replace(/dummy-passphrase-for-test/g, '***');
const firstLine = value => typeof value === 'string' ? value.trim().split(/\r?\n/, 1)[0] : '';
const diagnostic = r => redact(firstLine(r.stderr) || r.error?.message || r.signal || 'exit ' + r.status);

function run(bin, args, options = {}) {
  return spawnSync(bin, args, {
    encoding: 'utf8', timeout: 15000, killSignal: 'SIGKILL', maxBuffer: 4 * 1024 * 1024,
    ...options,
  });
}

function checked(r, label) {
  if (r.status !== 0 || r.error) throw new Error(label + ' — ' + diagnostic(r));
  return r.stdout;
}

// CLI JSON can have a trailing human-readable note. Try the full value first
// so arrays, strings and scalar config values are handled as well as objects.
function cliJson(stdout) {
  const lines = stdout.trim().split(/\r?\n/);
  while (lines.length) {
    try { return JSON.parse(lines.join('\n')); } catch { lines.pop(); }
  }
  throw new Error('CLI stdout did not contain JSON');
}

function options() {
  const { values } = parseArgs({ options: {
    new: { type: 'string', default: path.join(repo, 'target/lab/mistl') },
    old: { type: 'string', multiple: true, default: [] },
    cache: { type: 'string', default: path.join(tmpdir(), 'mistl-compat-cache') },
    cases: { type: 'string', default: Object.keys(cases).join(',') },
    out: { type: 'string' },
    strict: { type: 'boolean' },
    p2p: { type: 'boolean' },
    list: { type: 'boolean' },
  } });
  return values;
}

function releaseInputs(overrides) {
  const { releases } = readJson(path.join(repo, 'tests/compat/releases.json'));
  const local = new Map();
  for (const entry of overrides) {
    const i = entry.indexOf('=');
    assert(i > 0 && i < entry.length - 1, '--old requires TAG=PATH');
    const tag = entry.slice(0, i);
    assert(releases.some(r => r.tag === tag), 'Unknown pinned tag ' + tag);
    assert(!local.has(tag), 'Duplicate --old for ' + tag);
    local.set(tag, path.resolve(entry.slice(i + 1)));
  }
  return releases.filter(r => !local.size || local.has(r.tag)).map(r => [r, local.get(r.tag)]);
}

function targetTriple() {
  const arch = { x64: 'x86_64', arm64: 'aarch64' }[process.arch];
  const os = { linux: 'unknown-linux-gnu', darwin: 'apple-darwin' }[process.platform];
  assert(arch && os, 'Unsupported host ' + process.platform + '/' + process.arch);
  return arch + '-' + os;
}

function versionInfo(bin, env) {
  const stdout = checked(run(bin, ['--version'], { env }), 'mistl --version');
  const version = stdout.trim().match(/^mistl (\S+) (\S+)\r?\nbuild ([a-f0-9]{64})$/);
  assert(version, 'Expected mistl --version to include the channel and build ID. Build with ' + stableBuild);
  assert.equal(version[2], 'stable', 'Expected a stable-channel build. Build with ' + stableBuild);
  return { version: version[1], build_id: version[3] };
}

function stageBinary(source, bin, expectedSha) {
  mkdirSync(path.dirname(bin), { recursive: true });
  copyFileSync(source, bin);
  const sha256 = sha(readFileSync(bin));
  if (expectedSha) assert.equal(sha256, expectedSha, 'SHA-256 mismatch for ' + source);
  chmodSync(bin, 0o755);
  return sha256;
}

function acquireRelease(release, local, triple, cache, root, env) {
  const asset = release.assets[triple];
  assert(asset, 'No pinned ' + release.tag + ' asset for ' + triple);
  const file = local ?? path.join(cache, asset.name);
  if (!local && !existsSync(file)) {
    mkdirSync(cache, { recursive: true });
    const staging = mkdtempSync(path.join(cache, '.download-'));
    const download = path.join(staging, asset.name);
    try {
      const url = 'https://github.com/tik-choco/mistl/releases/download/' + release.tag + '/' + asset.name;
      log('Downloading ' + asset.name);
      checked(run('curl', ['-q', '-sSfL', '--connect-timeout', '15', '-o', download, url], { timeout: 180000 }), 'curl');
      assert.equal(sha(readFileSync(download)), asset.sha256, 'SHA-256 mismatch for downloaded ' + asset.name);
      try { linkSync(download, file); } catch (error) { if (error.code !== 'EEXIST') throw error; }
    } finally {
      rmSync(staging, { recursive: true, force: true });
    }
  }
  const bin = path.join(root, 'bin', release.tag, 'mistl');
  const actual_sha256 = stageBinary(file, bin, asset.sha256);
  const info = versionInfo(bin, env);
  assert.equal(info.version, release.tag.slice(1), 'Published binary version');
  assert.equal(info.build_id, release.build_id, 'Published binary build ID');
  return { bin, info, report: { ...release, actual_sha256 } };
}

let interrupted = false;
const cancelled = new AbortController();
function onInterrupt() {
  interrupted = true;
  cancelled.abort();
}
async function checkpoint() {
  await tick();
  if (interrupted) throw new Error('Interrupted by SIGINT');
}

async function waitFor(what, fn, ms, { every = 200, cleanup = false } = {}) {
  const deadline = Date.now() + ms;
  let last;
  do {
    if (!cleanup) await checkpoint();
    try {
      const result = await fn();
      if (result) return result;
    } catch (error) { last = error; }
    await sleep(every);
  } while (Date.now() < deadline);
  throw new Error('Timed out waiting for ' + what + (last ? ' — ' + firstLine(last.message) : ''));
}

function alive(pid) {
  try { process.kill(pid, 0); } catch (error) { return error.code !== 'ESRCH'; }
  // Detached children can remain zombies under a container PID 1.
  if (process.platform === 'linux') {
    try { return !/\) Z /.test(readFileSync('/proc/' + pid + '/stat', 'utf8')); }
    catch (error) { return error.code !== 'ENOENT'; }
  }
  return true;
}

function isMissing(r) {
  return /unrecognized subcommand|unknown (?:[\w-]+ )?command\s*:|unsupported (?:[\w-]+ )?command\s*:/i.test(r.stderr ?? '');
}

function blockedOffline(r) {
  return r.status !== 0 && /external connections are OFF/.test(r.stderr ?? '');
}

class Box {
  constructor(root, name, activeBoxes, builds) {
    this.name = name;
    this.dir = path.join(root, name);
    this.state = path.join(this.dir, 'state');
    this.data = path.join(this.state, 'stable', name, 'data');
    this.discovery = path.join(this.data, 'daemon.json');
    this.env = { HOME: path.join(this.dir, 'home'), TMPDIR: root, PATH: process.env.PATH ?? '/usr/bin:/bin' };
    this.args = ['--state-dir', this.state, '--instance', name, '--no-tray'];
    this.activeBoxes = activeBoxes;
    this.builds = builds;
    this.pids = new Set();
    mkdirSync(this.env.HOME, { recursive: true });
    mkdirSync(this.data, { recursive: true, mode: 0o700 });
    // Stable daemons register login autostart on first use unless already decided.
    writeFileSync(path.join(this.data, 'autostart-decided'), '');
  }

  raw(args, { bin = this.bin, timeout, input, env } = {}) {
    return run(bin, [...this.args, ...args], { ...(timeout ? { timeout } : {}), input,
      cwd: this.dir, env: { ...this.env, ...env } });
  }

  cli(args, options) {
    return checked(this.raw(args, options), args.slice(0, 2).join(' '));
  }

  json(args, options) { return cliJson(this.cli(args, options)); }

  status() {
    const info = this.json(['daemon', 'status']);
    if (Number.isInteger(info.pid) && info.pid > 1) this.pids.add(info.pid);
    return info;
  }

  marker() {
    assert.deepEqual(readJson(path.join(this.data, 'instance.json')),
      { schema: 1, channel: 'stable', instance: this.name }, 'Instance marker');
  }

  async start(build) {
    await checkpoint();
    assert(!this.activeBoxes.has(this), 'Box is already active');
    this.bin = build.bin;
    this.activeBoxes.add(this);
    const started = this.raw(['daemon', 'start'], { timeout: 35000 });
    const failedPid = Number(started.stderr?.match(/daemon \(pid (\d+)\)/)?.[1]);
    if (failedPid > 1) this.pids.add(failedPid);
    checked(started, 'daemon start');
    const info = this.status();
    assert.equal(info.build?.build_id, build.info.build_id, 'Running daemon build ID');
    assert.equal(info.network?.state, 'off', 'Fresh and migrated instances should start offline');
    this.marker();
  }

  async stop() {
    if (!this.activeBoxes.has(this)) return;
    let stoppedPid;
    await waitFor(this.name + ' to stop', () => {
      let info;
      try { info = readJson(this.discovery); }
      catch (error) { if (error.code !== 'ENOENT') throw error; }
      const pid = info?.pid;
      if (Number.isInteger(pid) && pid > 1) this.pids.add(pid);
      // Track a replacement PID if network on relaunched mid-cleanup.
      const bin = this.builds.get(info?.build_id) ?? this.bin;
      if (pid !== stoppedPid || stoppedPid === undefined) {
        const stop = this.raw(['daemon', 'stop'], { bin, timeout: 5000 });
        if (stop.status === 0) stoppedPid = pid;
      }
      const status = this.raw(['daemon', 'status'], { bin, timeout: 5000 });
      if (status.status === 0) {
        const running = cliJson(status.stdout).pid;
        if (Number.isInteger(running) && running > 1) this.pids.add(running);
        return false;
      }
      return !status.error && !Array.from(this.pids).some(alive);
    }, 45000, { cleanup: true });
    this.pids.clear();
    this.activeBoxes.delete(this);
  }

  fixture() {
    const file = path.join(this.dir, 'compat-payload.bin');
    writeFileSync(file, Buffer.from([0, 109, 105, 115, 116, 108, 255, 10]));
    return file;
  }
}

async function withDaemon(box, build, fn) {
  try {
    await box.start(build);
    return await fn();
  } finally {
    await box.stop();
  }
}

class Matrix {
  constructor(results, old, root, activeBoxes, builds) {
    Object.assign(this, { results, old, root, activeBoxes, builds });
  }
  box(name) {
    const box = new Box(this.root, this.old.replaceAll('.', '-') + '-' + name, this.activeBoxes, this.builds);
    box.old = this.old;
    return box;
  }
  add(name, direction, check, status, start, detail) {
    // Also mask tokens in nested detail fields, including stderr.
    const safe = JSON.parse(JSON.stringify(detail ?? null, (_, value) => typeof value === 'string' ? redact(value) : value));
    this.results.push({ old: this.old, case: name, ...(direction ? { direction } : {}),
      check, status, ms: Date.now() - start, detail: safe });
    if (status === 'fail') log(this.old + ' ' + name + ' ' + check + ' FAIL ' + JSON.stringify(safe));
  }
  async check(name, direction, label, fn) {
    const start = Date.now();
    try {
      await checkpoint();
      const detail = await fn();
      this.add(name, direction, label, 'pass', start, detail);
      return true;
    } catch (error) {
      if (interrupted) throw error;
      this.add(name, direction, label, 'fail', start, firstLine(error.message || String(error)));
      return false;
    }
  }
  async command(direction, box, bin, args, { check = args.join(' '), verify, offlineNA } = {}) {
    await checkpoint();
    const start = Date.now();
    const r = box.raw(args, { bin });
    const detail = { exit_code: r.status, ok: r.status === 0 && !r.error, stderr: firstLine(r.stderr) };
    let status = detail.ok ? 'pass' : 'fail';
    if (!detail.ok) {
      if (Number.isInteger(r.status) && (isMissing(r) || (offlineNA && blockedOffline(r)))) status = 'n/a';
      if (r.error || r.signal) detail.error = diagnostic(r);
    }
    if (detail.ok && verify) {
      try { verify(r.stdout); }
      catch (error) {
        status = 'fail';
        detail.ok = false;
        detail.error = firstLine(error.message);
      }
    }
    this.add('cli', direction, check, status, start, detail);
    return status;
  }
}

const configValues = { 'stream.frame_rate': 25, 'stream.max_width': 640, 'scheduler.enabled': false };
// Commands, assets and state that v0.4.0-beta.2 added. Older releases have
// nothing to compare them with. The pins are listed oldest first.
const beta2 = 'v0.4.0-beta.2';
const pinnedTags = readJson(path.join(repo, 'tests/compat/releases.json')).releases.map(release => release.tag);
assert(pinnedTags.includes(beta2), 'Missing pin ' + beta2);
const hasBeta2 = tag => pinnedTags.indexOf(tag) >= pinnedTags.indexOf(beta2);
const configValue = (config, key) => key.split('.').reduce((value, part) => value?.[part], config);
const directions = (old, newer) => [
  ['old client → new daemon', old, newer, 'new'],
  ['new client → old daemon', newer, old, 'old'],
];

const beta2Reads = [
  ['agent', 'ls'], ['board', 'ls', '--json'], ['board', 'task', 'ls', '--json'],
  ['agentnet', 'status'], ['agentnet', 'net', 'list'], ['companion', 'ls'],
  ['diag', 'storage'], ['vm', 'templates'],
];

async function cliCase(m, old, newer) {
  for (const [direction, client, daemon, side] of directions(old, newer)) {
    await m.check('cli', direction, 'daemon lifecycle', async () => {
      const box = m.box('cli-' + side);
      await withDaemon(box, daemon, async () => {
        const cmd = (args, options) => m.command(direction, box, client.bin, args, options);
        await cmd(['status'], { verify: stdout => assert.equal(cliJson(stdout).daemon?.build?.build_id, daemon.info.build_id) });
        await cmd(['daemon', 'status'], { verify: stdout => assert.equal(cliJson(stdout).build?.build_id, daemon.info.build_id) });
        await cmd(['build-info'], { verify: stdout => assert.equal(cliJson(stdout).build_id, client.info.build_id) });
        const reads = [
          ['key', 'did'], ['key', 'list'], ['profile', 'show'], ['config', 'show'],
          ['store', 'ls', '--json'], ['sched', 'ls'], ['authz', 'token', 'list', '--json'],
          ['vm', 'ls', '--json'], ['tunnel', 'ls'], ['update', 'status'], ['nostr', 'status', '--json'],
          ['web', 'ls', '--json'],
          ...(hasBeta2(m.old) ? beta2Reads : []),
        ];
        for (const args of reads) await cmd(args);
        for (const key of Object.keys(configValues)) {
          await cmd(['config', 'get', key], { offlineNA: true });
        }
        await cmd(['config', 'set', 'stream.frame_rate', '25'], {
          verify: () => assert.equal(configValue(box.json(['config', 'show']), 'stream.frame_rate'), 25),
        });
        await cmd(['profile', 'set', 'display_name', 'Compat E2E'], {
          verify: () => assert.equal(box.json(['profile', 'show']).display_name, 'Compat E2E'),
        });
        const input = box.fixture();
        const output = path.join(box.dir, 'retrieved.bin');
        let cid;
        const put = await cmd(['store', 'put', input, '--json'], {
          check: 'store put FILE --json',
          verify(stdout) {
            cid = cliJson(stdout).cid;
            assert(typeof cid === 'string' && cid.length, 'Expected a content ID');
          },
        });
        if (put === 'pass') {
          await cmd(['store', 'get', cid, '--output', output, '--json'], {
            check: 'store get CID --output FILE --json',
            verify: () => assert(readFileSync(input).equals(readFileSync(output)), 'Retrieved bytes differ'),
          });
        } else {
          m.add('cli', direction, 'store get CID --output FILE --json', put === 'n/a' ? 'n/a' : 'skipped',
            Date.now(), 'Requires a successful store put');
        }
      });
    });
  }
}

// v0.4.0-beta.1 src/web/server.rs GET dispatch and src/web/assets.rs allowlist.
const featureNames = [
  'authz', 'identity', 'tunnel-graph', 'topology', 'nostr', 'escrow',
  'storage', 'chat', 'messenger', 'peers', 'vm', 'webhost',
];
const dashboardRoutes = [
  ['/', ctx => ctx.base.search, 303],
  ['/', '', 200],
  ['/index.html', '', 200],
  ['/favicon.png', '', 200],
  ...featureNames.flatMap(name => ['js', 'css'].map(ext => ['/assets/features/' + name + '.' + ext, '', 200])),
  ['/api/dev/instance', '', 200],
  ['/api/store/download', ctx => '?cid=' + encodeURIComponent(ctx.cid), 200],
  ['/api/store/sandbox-download', ctx => '?path=' + encodeURIComponent(ctx.sandboxPath), 200],
  ['/api/ai/media/missing/0', '', 404],
  ['/api/escrow/export', '', 200],
];

// Added by v0.4.0-beta.2, same files.
const beta2Routes = [
  'agentnet.js', 'diagnostics.js', 'diagnostics.css', 'local-models.js', 'local-models.css',
  'tunnel-panel.js', 'tunnel-panel.css',
].map(file => ['/assets/features/' + file, '', 200]);

// v0.4.0-beta.1 docs/service-api.md (usage/management) and
// src/web/service_api.rs dispatch (MCP inventory and pairing status).
const serviceRoutes = [
  ...['info', 'usage', 'usage/events'].map(route => [route, 'usage', 200]),
  ...['grants', 'tokens', 'caps', 'mcp/providers', 'mcp/audit', 'mcp/pair'].map(route => [route, 'manage', 200]),
  ['mcp/pair/compat-missing', 'manage', 404],
];

// v0.4.0-beta.1 src/ai/api_server.rs and src/ai/endpoints.rs local model
// catalog routes. The other AI GET handlers relay to a configured backend.
const modelRoutes = [['/v1/models', 200], ['/v1/models/compat-missing', 404]];

function loopback(value) {
  const url = new URL(value);
  assert(url.protocol === 'http:' && ['127.0.0.1', 'localhost', '[::1]'].includes(url.hostname)
    && !url.username && !url.password, 'Expected a loopback HTTP listener');
  return url;
}

async function request(url, options = {}) {
  const signal = AbortSignal.any([cancelled.signal, AbortSignal.timeout(10000)]);
  const response = await fetch(loopback(url), { ...options, redirect: 'manual', signal });
  const type = response.headers.get('content-type')?.split(';', 1)[0] ?? '';
  let body;
  if (type === 'application/json') {
    try { body = await response.json(); }
    catch { throw new Error('Invalid JSON in HTTP ' + response.status + ' response'); }
  } else {
    await response.arrayBuffer();
  }
  const shape = Array.isArray(body) ? 'array' : body === null ? 'null' : typeof body;
  const keys = shape === 'object' ? Object.keys(body).sort() : [];
  return { status: response.status, headers: response.headers, body, shape, keys };
}

async function dashboardInfo(box) {
  const status = await waitFor('dashboard on ' + box.name, () => {
    const stdout = box.cli(['daemon', 'status']);
    const textUrl = stdout.match(/^dashboard:\s+(\S+)/m)?.[1];
    let data;
    try { data = cliJson(stdout); } catch (error) { if (!textUrl) throw error; }
    const url = data?.dashboard ?? textUrl;
    return url && { url, build: data?.build };
  }, 15000);
  return { base: loopback(status.url), build: status.build };
}

async function dashboard(box) {
  const info = await dashboardInfo(box);
  const { base } = info;
  assert(base.searchParams.has('token'), 'Dashboard URL is missing its login token');
  const login = await request(base);
  assert.equal(login.status, 303, 'Dashboard login redirect');
  const cookie = login.headers.get('set-cookie')?.split(';', 1)[0];
  assert(cookie, 'Dashboard login did not set a session cookie');
  return { ...info, cookie };
}

function token(box, scope) {
  const secret = box.cli(['authz', 'token', 'create', 'compat', '--scope', scope]).trim();
  assert(/^mst_[A-Za-z0-9_-]+$/.test(secret), 'Expected a newly issued API token');
  return secret;
}

function serviceGet(ctx, route, secret) {
  return request(new URL('/service/v1/' + route, ctx.base), { headers: { authorization: 'Bearer ' + secret } });
}

async function dashboardCall(ctx, cmd, args = {}) {
  const { instance_id, build_id } = ctx.build;
  const result = await request(new URL('/api/call', ctx.base), {
    method: 'POST',
    headers: {
      'x-mistl-ui': '1', 'x-mistl-instance': instance_id + '/' + build_id,
      cookie: ctx.cookie, 'content-type': 'application/json',
    },
    body: JSON.stringify({ cmd, args }),
  });
  if (result.status !== 200 || !result.body?.ok) {
    throw new Error(cmd + ' failed (HTTP ' + result.status + ') — ' + firstLine(result.body?.error));
  }
  return result.body.data;
}

const httpSummary = ({ status, shape, keys }) => ({ status, shape, keys });

async function httpProbes(box, side) {
  const ctx = await dashboard(box);
  const input = box.fixture();
  ctx.cid = box.json(['store', 'put', input, '--json']).cid;
  ctx.sandboxPath = box.json(['store', 'sandbox', 'import', input, '--json']).imported;
  assert(ctx.cid && ctx.sandboxPath, 'Missing HTTP download fixtures');
  const bearer = { usage: token(box, 'usage'), manage: token(box, 'manage') };
  const dashboardGet = route => request(new URL(route, ctx.base), { headers: { cookie: ctx.cookie } });
  box.json(['config', 'set', 'ai.api_listen', '127.0.0.1:0']);
  const serving = box.raw(['ai', 'serve', 'start']);
  let api;
  let apiError;
  if (serving.status === 0) {
    const listen = cliJson(serving.stdout).listen;
    assert(typeof listen === 'string', 'AI API did not report its listen address');
    api = loopback('http://' + listen);
  } else if (!(side === 'old' && blockedOffline(serving))) {
    apiError = 'ai serve start — ' + diagnostic(serving);
  }

  const probes = new Map();
  const missingDashboard = await dashboardGet('/api/compat-e2e-unknown-route');
  const missingService = await serviceGet(ctx, 'compat-e2e-unknown-route', bearer.manage);
  const probe = async (label, expected, get, missing) => {
    await checkpoint();
    const start = Date.now();
    try {
      const response = await get();
      const absent = response.status === 404 && missing?.status === 404 && isDeepStrictEqual(response.body, missing.body);
      probes.set(label, { summary: httpSummary(response), expected, absent, ms: Date.now() - start });
    } catch (error) {
      if (interrupted) throw error;
      probes.set(label, { error: firstLine(error.message), ms: Date.now() - start });
    }
  };

  for (const [route, query, expected] of [...dashboardRoutes, ...(hasBeta2(box.old) ? beta2Routes : [])]) {
    const label = 'GET ' + route + (typeof query !== 'function' ? '' :
      route === '/' ? '?token=…' : route.endsWith('/download') ? '?cid=…' : '?path=…');
    await probe(label, expected, () => dashboardGet(route + (typeof query === 'function' ? query(ctx) : query)), missingDashboard);
  }
  for (const [route, scope, expected] of serviceRoutes) {
    await probe('GET /service/v1/' + route, expected, () => serviceGet(ctx, route, bearer[scope]), missingService);
  }
  for (const [route, expected] of modelRoutes) {
    if (api) {
      // The local API defaults to accepting loopback requests without a bearer.
      await probe('GET ' + route, expected, () => request(new URL(route, api)));
    } else {
      probes.set('GET ' + route, apiError ? { error: apiError } :
        { unavailable: 'Old daemon blocks ai serve start while offline' });
    }
  }
  return probes;
}

async function httpCase(m, old, newer) {
  const observations = [];
  for (const [side, build] of [['old', old], ['new', newer]]) {
    await m.check('http', side, 'daemon lifecycle and HTTP setup', async () => {
      const box = m.box('http-' + side);
      observations.push(await withDaemon(box, build, () => httpProbes(box, side)));
    });
  }
  if (observations.length !== 2) return;
  const [before, after] = observations;
  for (const [label, a] of before) {
    const b = after.get(label);
    const detail = { old: a.summary, new: b.summary };
    let status = 'pass';
    if (a.error || b.error) {
      status = 'fail';
      detail.error = { old: a.error, new: b.error };
    } else if (a.unavailable) {
      const models = label !== 'GET /v1/models' || ['data', 'object'].every(key => b.summary?.keys.includes(key));
      status = b.summary?.status === b.expected && models ? 'n/a' : 'fail';
      detail.reason = status === 'n/a' ? a.unavailable : 'Unexpected new model API response';
    } else if (a.summary.status !== a.expected) {
      status = 'fail';
      detail.reason = 'Unexpected baseline HTTP status (expected ' + a.expected + ')';
    } else if (!a.absent && (b.absent || (a.summary.status !== 404 && b.summary.status === 404))) {
      status = 'removed';
    } else if (!isDeepStrictEqual(a.summary, b.summary)) {
      status = 'changed';
    } else if (a.absent && b.absent) {
      status = 'n/a';
      detail.reason = 'Missing record and missing route return the same response';
    }
    m.add('http', undefined, label, status, Date.now() - (a.ms ?? 0) - (b.ms ?? 0), detail);
  }
}

async function mcpExchange(box, client) {
  const child = spawn(client.bin, [...box.args, 'mcp'], { env: box.env, cwd: box.dir });
  const lines = createInterface({ input: child.stdout });
  let stderr = '';
  child.stderr.on('data', chunk => { stderr = (stderr + chunk).slice(0, 4096); });
  const closed = new Promise(resolve => {
    child.once('error', error => resolve({ error: error.message }));
    child.once('close', (code, signal) => resolve({ code, signal }));
  });
  const expired = AbortSignal.any([cancelled.signal, AbortSignal.timeout(20000)]);
  const replies = lines[Symbol.asyncIterator]();
  const send = body => child.stdin.write(JSON.stringify({ jsonrpc: '2.0', ...body }) + '\n');
  // Keep stdin open until both replies arrive. EOF can end the daemon relay.
  const stop = () => child.kill('SIGKILL');
  expired.addEventListener('abort', stop, { once: true });
  child.stdin.on('error', () => {}); // A closed child is reported through its exit.
  async function reply(id) {
    for (;;) {
      const line = await replies.next();
      if (line.done) {
        const exit = await closed;
        throw new Error(expired.aborted ? 'MCP exchange interrupted or timed out' :
          'MCP exited before response ' + id + ' — ' + (firstLine(stderr) || exit.error || exit.code || exit.signal));
      }
      let message;
      try { message = JSON.parse(line.value); } catch { throw new Error('Invalid MCP stdout JSON'); }
      if (message.id !== id) continue;
      assert(message.jsonrpc === '2.0' && message.result && !message.error,
        'MCP response ' + id + ' did not contain a result' + (message.error?.code ? ' (' + message.error.code + ')' : ''));
      return message.result;
    }
  }

  try {
    send({ id: 1, method: 'initialize', params: {
      protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'compat-e2e', version: '0' },
    } });
    const init = await reply(1);
    assert(typeof init.protocolVersion === 'string', 'MCP initialize omitted the negotiated protocol version');
    send({ method: 'notifications/initialized' });
    send({ id: 2, method: 'tools/list' });
    const list = await reply(2);
    assert(Array.isArray(list.tools), 'MCP tools/list must return an array');
    child.stdin.end();
    const exit = await closed;
    assert(exit.code === 0, 'MCP exit — ' + (firstLine(stderr) || exit.error || exit.signal || exit.code));
    return { protocol_version: init.protocolVersion, tools: list.tools.length };
  } finally {
    lines.close();
    stop();
    await closed;
    expired.removeEventListener('abort', stop);
  }
}

async function mcpCase(m, old, newer) {
  for (const [direction, client, daemon, side] of directions(old, newer)) {
    const box = m.box('mcp-' + side);
    await m.check('mcp', direction, 'initialize and tools/list',
      () => withDaemon(box, daemon, () => mcpExchange(box, client)));
  }
}

function hashState(dir) {
  const files = {};
  const ignored = new Set(['daemon.log', 'daemon.lock', 'daemon.json']);
  function walk(current) {
    for (const entry of readdirSync(current, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name))) {
      const file = path.join(current, entry.name);
      if (entry.isDirectory()) walk(file);
      else if (entry.isFile() && !ignored.has(entry.name)) {
        const bytes = readFileSync(file);
        files[path.relative(dir, file)] = { sha256: sha(bytes), size: bytes.length };
      }
    }
  }
  walk(dir);
  return files;
}

function diffState(before, after) {
  const added = {}, changed = {}, removed = {};
  for (const [file, hash] of Object.entries(before)) {
    if (!Object.hasOwn(after, file)) removed[file] = hash;
    else if (!isDeepStrictEqual(hash, after[file])) changed[file] = { before: hash, after: after[file] };
  }
  for (const [file, hash] of Object.entries(after)) {
    if (!Object.hasOwn(before, file)) added[file] = hash;
  }
  return { added, changed, removed };
}

function did(box) {
  const value = box.json(['key', 'did']).did;
  assert(typeof value === 'string' && value.startsWith('did:key:'), 'Expected a DID');
  return value;
}

// Only fields the older release knows: a new version may add others.
function readBoard(box) {
  const pick = ({ id, kind, channel, author, body, status }) => ({ id, kind, channel, author, body, status });
  return {
    threads: box.json(['board', 'ls', '--json']).threads.map(pick),
    tasks: box.json(['board', 'task', 'ls', '--json']).tasks.map(pick),
  };
}

function readState(box) {
  const config = box.json(['config', 'show']);
  const tokens = box.json(['authz', 'token', 'list', '--json']);
  // Using the token updates last_used_at. Its hint and hash are unnecessary.
  const tokenMetadata = tokens.map(({ last_used_at, hint, hash, token: secret, ...metadata }) => metadata);
  const sched = box.cli(['sched', 'ls']).trim().split(/\r?\n/);
  assert(sched[0] === 'no scheduled jobs' || sched[0].startsWith('ID\tNAME\t'), 'Unexpected sched ls output');
  // Compare only persisted columns (ID, name, enabled and schedule).
  const jobs = sched.slice(1).filter(line => line.includes('\t')).map(line => line.split('\t').slice(0, 4));
  return {
    did: did(box),
    keys: box.json(['key', 'list']),
    profile: box.json(['profile', 'show']),
    config: Object.fromEntries(Object.keys(configValues).map(key => [key, configValue(config, key)])),
    store: box.json(['store', 'ls', '--json']),
    tokens: tokenMetadata,
    jobs,
    ...(hasBeta2(box.old) ? { board: readBoard(box) } : {}),
  };
}

async function serviceTokenCheck(box, secret, expectedDid) {
  const ctx = await dashboardInfo(box);
  const result = await serviceGet(ctx, 'info', secret);
  assert.equal(result.status, 200, 'Usage token authentication');
  assert(result.body?.did === expectedDid, 'Service API returned a different DID');
  return { http_status: result.status };
}

async function migrationCase(m, old, newer, selected) {
  const seedCase = selected.has('upgrade') ? 'upgrade' : 'downgrade';
  const box = m.box('migration');
  const input = box.fixture();
  let cid, secret, baseline, filesBefore;
  const seeded = await m.check(seedCase, undefined, 'old state and file hashes', async () => {
    await withDaemon(box, old, async () => {
      if (!box.json(['key', 'list']).length) box.json(['key', 'generate']);
      box.json(['profile', 'set', 'display_name', 'Compat Migration']);
      for (const [key, value] of Object.entries(configValues)) {
        box.json(['config', 'set', key, JSON.stringify(value)]);
      }
      cid = box.json(['store', 'put', input, '--json']).cid;
      assert(typeof cid === 'string' && cid.length, 'Old store put omitted its content ID');
      secret = token(box, 'usage');
      const start = Date.now();
      const job = box.raw(['sched', 'add', '--name', 'compat-disabled', '--schedule', '@daily', '--command', 'true', '--disabled']);
      if (blockedOffline(job)) {
        m.add(seedCase, undefined, 'seed disabled scheduler job', 'n/a', start, diagnostic(job));
      } else {
        checked(job, 'sched add');
        m.add(seedCase, undefined, 'seed disabled scheduler job', 'pass', start);
      }
      if (hasBeta2(m.old)) {
        box.json(['agent', 'register', 'compat', '--json']);
        box.json(['board', 'post', 'compat', 'Compat post', '--json']);
        box.json(['board', 'task', 'add', 'compat', 'Compat task', '--json']);
      }
      baseline = readState(box);
      if (hasBeta2(m.old)) assert.equal(baseline.board.threads.length, 2, 'Seeded board threads');
      assert.deepEqual(baseline.config, configValues, 'Seeded config values');
      assert(baseline.tokens.some(row => row.name === 'compat' && row.scopes?.includes('usage')), 'Missing seeded usage token');
      await serviceTokenCheck(box, secret, baseline.did);
    });
    filesBefore = hashState(box.state);
    return { state: baseline, files: filesBefore };
  });
  if (!seeded) {
    for (const phase of ['upgrade', 'downgrade'].filter(name => selected.has(name))) {
      m.add(phase, undefined, 'reopen migrated state', 'skipped', Date.now(), 'Requires successfully seeded old state');
    }
    return;
  }

  const verify = async (phase, build) => {
    const label = phase === 'upgrade' ? 'reopen old state with new daemon' : 'reopen new state with old daemon';
    return m.check(phase, undefined, label, async () => {
      await withDaemon(box, build, async () => {
        const snapshot = readState(box);
        for (const key of Object.keys(baseline)) {
          await m.check(phase, undefined, key, () => {
            assert(isDeepStrictEqual(snapshot[key], baseline[key]), key + ' differs from the old state');
          });
        }
        await m.check(phase, undefined, 'stored bytes', () => {
          const output = path.join(box.dir, phase + '-retrieved.bin');
          box.json(['store', 'get', cid, '--output', output, '--json']);
          assert(readFileSync(input).equals(readFileSync(output)), 'Retrieved bytes differ');
        });
        await m.check(phase, undefined, 'usage token GET /service/v1/info', () => serviceTokenCheck(box, secret, baseline.did));
        await m.check(phase, undefined, 'instance marker', () => box.marker());
        if (phase === 'upgrade') {
          // Saving a setting writes config.toml in the new shape (every new
          // section), which the downgrade then has to read.
          await m.check(phase, undefined, 'new daemon rewrites config.toml', () => {
            for (const [key, value] of Object.entries(configValues)) {
              box.json(['config', 'set', key, JSON.stringify(value)]);
            }
            assert(isDeepStrictEqual(readState(box).config, configValues), 'Config values changed on save');
          });
          if (hasBeta2(m.old)) {
            // As the agent the old version registered. The downgrade reads it back.
            await m.check(phase, undefined, 'new daemon adds a board post', () => {
              box.json(['board', 'post', 'compat', 'Compat post after the update', '--json']);
              const board = readBoard(box);
              assert.equal(board.threads.length, baseline.board.threads.length + 1, 'Board threads');
              baseline.board = board;
            });
          }
        }
      });
    });
  };

  let migrated;
  if (selected.has('upgrade')) migrated = await verify('upgrade', newer);
  else {
    // The downgrade still needs a real new daemon to open and use the old files.
    migrated = await m.check('downgrade', undefined, 'migration setup with new daemon', () =>
      withDaemon(box, newer, async () => {
        assert(did(box) === baseline.did, 'New daemon DID differs from the old state');
        box.json(['store', 'get', cid, '--output', path.join(box.dir, 'new-retrieved.bin'), '--json']);
        await serviceTokenCheck(box, secret, baseline.did);
      }));
  }
  if (!box.activeBoxes.has(box)) {
    await m.check(seedCase, undefined, 'migration file diff', () => diffState(filesBefore, hashState(box.state)));
  }
  if (selected.has('downgrade')) {
    if (migrated) await verify('downgrade', old);
    else m.add('downgrade', undefined, 'reopen new state with old daemon', 'skipped', Date.now(), 'Requires a completed new-daemon lifecycle');
  }
}

async function backupCase(m, old, newer) {
  const env = { MISTL_KEY_PASSPHRASE: 'dummy-passphrase-for-test' };
  for (const [direction, source, target] of [['old → new', old, newer], ['new → old', newer, old]]) {
    const side = source === old ? 'old' : 'new';
    await m.check('backup', direction, 'encrypted envelope and DID', async () => {
      const from = m.box('export-' + side);
      const to = m.box('import-' + side);
      const envelope = path.join(from.dir, 'identity-envelope.json');
      const expected = await withDaemon(from, source, () => {
        const value = did(from);
        from.cli(['key', 'export', '--out', envelope], { env, timeout: 30000 });
        const backup = readJson(envelope);
        assert(typeof backup.cipherText === 'string' && backup.cipherText.length, 'Expected an encrypted identity envelope');
        return value;
      });
      await withDaemon(to, target, () => {
        const existing = to.json(['key', 'list']);
        const args = ['key', 'import', envelope];
        if (existing.length) args.push('--force'); // Only the fresh, isolated destination.
        to.cli(args, { env, timeout: 30000 });
      });
      await withDaemon(to, target, () => assert(did(to) === expected, 'Imported DID differs'));
    });
  }
}

async function networkOn(box) {
  const before = box.status().pid;
  const reply = box.raw(['network', 'on'], { timeout: 60000 });
  // Finish tracking the replacement even if SIGINT arrived during the change.
  if (reply.status === 0 || reply.error) {
    await waitFor(box.name + ' network on after restart', () => {
      const info = box.status();
      return info.pid !== before && info.network?.state === 'on';
    }, 30000, { cleanup: true });
  }
  checked(reply, 'network on');
}

async function deliver(from, to, fromDid, toDid) {
  const started = Date.now();
  let attempt = 0;
  while (Date.now() - started < 90000) {
    await checkpoint();
    const text = 'compat-e2e ' + randomBytes(12).toString('hex');
    attempt++;
    try {
      const { message } = await dashboardCall(from, 'dm.send', { did: toDid, text });
      await waitFor('receiver DM and sender acknowledgment', async () => {
        const received = await dashboardCall(to, 'dm.history', { did: fromDid });
        if (!received.messages.some(row => row.text === text)) return false;
        const sent = await dashboardCall(from, 'dm.history', { did: toDid });
        return sent.messages.some(row => row.id === message.id && row.status === 'delivered');
      }, 5000, { every: 500 });
      return { delivery_ms: Date.now() - started, attempt };
    } catch (error) {
      if (interrupted) throw error;
      await sleep(500);
    }
  }
  throw new Error('DM was not received and acknowledged within 90s');
}

async function p2pCase(m, old, newer) {
  const a = m.box('p2p-old');
  const b = m.box('p2p-new');
  await m.check('p2p', undefined, 'daemon lifecycle and mutual peer discovery', () =>
    withDaemon(a, old, () => withDaemon(b, newer, async () => {
      const room = 'compat' + randomBytes(8).toString('hex');
      for (const box of [a, b]) {
        await networkOn(box);
        box.json(['tunnel', 'room', room]);
        assert.equal(box.json(['tunnel', 'start']).room, room);
      }
      const [oldCtx, newCtx] = await Promise.all([dashboard(a), dashboard(b)]);
      const [oldDid, newDid] = [did(a), did(b)];
      const sees = async (ctx, want) => {
        const { peers } = await dashboardCall(ctx, 'peers.ls');
        return peers.some(row => row.did === want && row.online && row.rooms.includes(room));
      };
      await waitFor('mutual room peers', async () => await sees(oldCtx, newDid) && await sees(newCtx, oldDid),
        120000, { every: 1000 });
      await m.check('p2p', 'old → new', 'DM delivered', () => deliver(oldCtx, newCtx, oldDid, newDid));
      await m.check('p2p', 'new → old', 'DM delivered', () => deliver(newCtx, oldCtx, newDid, oldDid));
    })));
}

function writeReports(dir, matrix, strict) {
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  const rows = new Map();
  const releases = matrix.releases.map(release => release.tag);
  const label = row => [row.case, row.direction, row.check].filter(Boolean).join(' / ');
  const md = value => redact(String(value)).replaceAll('|', '\\|').replace(/\r?\n/g, ' ');
  const failed = row => row.status === 'fail' || (strict && ['changed', 'removed'].includes(row.status));
  for (const row of matrix.results) {
    const key = label(row);
    if (!rows.has(key)) rows.set(key, new Map());
    rows.get(key).set(row.old, row.status);
  }
  const lines = [
    '# Cross-version compatibility', '', 'Generated ' + matrix.generated_at, '',
    '| Check | ' + releases.join(' | ') + ' |',
    '| ' + releases.map(() => '---').concat('---').join(' | ') + ' |',
    ...Array.from(rows, ([key, statuses]) => '| ' + md(key) + ' | ' +
      releases.map(tag => statuses.get(tag) ?? '—').join(' | ') + ' |'),
    '', '## Failures', '',
  ];
  const failures = matrix.results.filter(failed);
  for (const row of failures) lines.push('- ' + md(row.old + ' / ' + label(row) + ' (' + row.status + ') — ' +
    (typeof row.detail === 'string' ? row.detail : JSON.stringify(row.detail))));
  if (!failures.length) lines.push('None.');
  writeFileSync(path.join(dir, 'matrix.json'), JSON.stringify(matrix, null, 2) + '\n', { mode: 0o600 });
  writeFileSync(path.join(dir, 'matrix.md'), lines.join('\n') + '\n', { mode: 0o600 });
  log('Reports in ' + dir);
  return failures.length ? 1 : 0;
}

async function main() {
  const opts = options();
  if (opts.list) {
    for (const [name, detail] of Object.entries(cases)) console.log(name.padEnd(10) + detail);
    return;
  }
  const selected = new Set(opts.cases.split(',').map(value => value.trim()));
  for (const name of selected) assert(Object.hasOwn(cases, name), 'Unknown case ' + name);
  const inputs = releaseInputs(opts.old);
  const triple = targetTriple();
  const root = mkdtempSync(path.join(tmpdir(), 'mistl-compat-e2e-'));
  redactRoot = root;
  const work = path.join(root, 'work');
  const out = opts.out ? path.resolve(opts.out) : path.join(root, 'out');
  const cache = path.resolve(opts.cache);
  const activeBoxes = new Set();
  const matrix = {
    generated_at: new Date().toISOString(),
    host: { platform: process.platform, arch: process.arch, node: process.version },
    releases: [],
    results: [],
  };
  process.on('SIGINT', onInterrupt);
  try {
    const env = { PATH: process.env.PATH ?? '/usr/bin:/bin', HOME: path.join(work, 'home'), TMPDIR: root };
    mkdirSync(env.HOME, { recursive: true });
    const source = path.resolve(opts.new);
    const bin = path.join(work, 'bin', 'new', 'mistl');
    const sha256 = stageBinary(source, bin);
    const info = versionInfo(bin, env);
    const git = (...args) => checked(run('git', args, { cwd: repo }), 'git ' + args[0]).trim();
    // What the binary was built from, as it reports itself; the checkout
    // running this script may differ.
    const built = JSON.parse(checked(run(bin, ['build-info'], { env }), 'build-info'));
    matrix.new = { path_basename: redact(path.basename(source)), ...info, sha256,
      commit: built.commit, commit_dirty: built.dirty, mistlib_commit: built.mistlib?.commit ?? null,
      script_head: git('rev-parse', 'HEAD'), script_dirty: git('status', '--porcelain').length > 0 };
    const newer = { bin, info };
    log('Stable build ' + info.version + ' (' + info.build_id.slice(0, 12) + ')');
    const releases = [];
    for (const [release, local] of inputs) {
      await checkpoint();
      const old = acquireRelease(release, local, triple, cache, work, env);
      releases.push(old);
      matrix.releases.push(old.report);
    }

    const individual = { cli: cliCase, http: httpCase, mcp: mcpCase, backup: backupCase, p2p: p2pCase };
    for (const old of releases) {
      const builds = new Map([[old.info.build_id, old.bin], [info.build_id, bin]]);
      const m = new Matrix(matrix.results, old.report.tag, work, activeBoxes, builds);
      for (const name of Object.keys(cases)) {
        if (name === 'upgrade' && (selected.has('upgrade') || selected.has('downgrade'))) {
          log(m.old + ' migration');
          await migrationCase(m, old, newer, selected);
        }
        if (!selected.has(name) || !individual[name]) continue;
        if (name === 'p2p' && !opts.p2p) {
          m.add(name, undefined, 'DM exchange', 'skipped', Date.now(), 'Requires --p2p');
        } else {
          log(m.old + ' ' + name);
          await individual[name](m, old, newer);
        }
      }
    }
    await checkpoint();
  } finally {
    try {
      for (const box of activeBoxes) {
        try { await box.stop(); }
        catch (error) {
          matrix.results.push({ old: box.old, case: 'cleanup', check: box.name,
            status: 'fail', ms: 0, detail: redact(firstLine(error.message)) });
        }
      }
      if (matrix.new && matrix.releases.length) process.exitCode = writeReports(out, matrix, opts.strict);
      if (!activeBoxes.size) {
        rmSync(work, { recursive: true, force: true });
        if (!existsSync(path.join(root, 'out')) && !readdirSync(root).length) rmSync(root, { recursive: true });
      } else log('State retained for cleanup in ' + redact(work));
    } finally {
      process.off('SIGINT', onInterrupt);
    }
  }
}

try { await main(); }
catch (error) {
  console.error(redact(firstLine(error.message || String(error))));
  process.exitCode = interrupted ? 130 : 1;
}
