// Companion flow in TC Space's page with a real OpenClaw template VM.
//
// Everything is operated through TC Space's own production build, in two browser
// profiles that share nothing. The VM, the Board and the answers are real. The
// camera is not used. All state lives in an isolated directory that is removed
// afterwards.
//
// Needs Linux: it finds the VM's process in /proc to kill it.
//
//   npm ci && npm run build        # in the TC Space checkout
//   node scripts/test-companion-tcspace.mjs --tc-space ../tc-space \
//     --base-url http://127.0.0.1:11434/v1 --model qwen2.5:1.5b
// Options: --bin PATH, --accel kvm|tcg (default auto), --out FILE, --shots DIR
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { cpSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, readlinkSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { extname, join, resolve, sep } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { parseArgs, promisify } from 'node:util';

const { values: opt } = parseArgs({ options: {
  'tc-space': { type: 'string' }, 'base-url': { type: 'string' }, model: { type: 'string' },
  bin: { type: 'string', default: 'target/debug/mistl' }, accel: { type: 'string', default: 'auto' },
  out: { type: 'string' }, shots: { type: 'string' },
} });
if (!opt['tc-space'] || !opt['base-url'] || !opt.model) {
  console.error('usage: test-companion-tcspace.mjs --tc-space DIR --base-url URL --model MODEL [--bin PATH] [--accel kvm|tcg] [--out FILE] [--shots DIR]');
  process.exit(2);
}
const space = resolve(opt['tc-space']);
const { chromium } = createRequire(join(space, 'package.json'))('playwright');

const CHANNEL = 'companion-tcspace';
const MEMO = '架空のメモ。火曜日に紙のクジラが月のパン屋へ行く。青いボタンを二つ持っていく。扉は九時に開く。';
const root = mkdtempSync(join(tmpdir(), 'mistl-companion-tcspace-'));
const started = Date.now();
const report = { vm: 'real', tc_space: 'production build', camera: 'not used', model: opt.model, steps: [] };
const step = (name, detail = {}) => {
  const entry = { name, at_s: Math.round((Date.now() - started) / 1000), ...detail };
  report.steps.push(entry);
  console.log(JSON.stringify(entry));
};
const run = promisify(execFile);
const cli = async (...args) => (await run(resolve(opt.bin),
  ['--state-dir', join(root, 'state'), '--instance', 'companion-tcspace', '--no-tray', ...args],
  { maxBuffer: 16 << 20, timeout: 300_000 })).stdout.trim();
const json = async (...args) => JSON.parse(await cli(...args, '--json'));
async function until(what, check, seconds) {
  const begin = Date.now();
  for (;;) {
    const value = await check();
    if (value) return Math.round((Date.now() - begin) / 100) / 10;
    assert.ok(Date.now() - begin < seconds * 1000, `timed out: ${what}`);
    await sleep(100);
  }
}

const MIME = { '.html': 'text/html', '.js': 'text/javascript', '.css': 'text/css', '.wasm': 'application/wasm', '.svg': 'image/svg+xml', '.json': 'application/json', '.png': 'image/png' };
// A copy, so that a build in the checkout does not change the page during the test.
const dist = join(root, 'dist');
cpSync(join(space, 'dist'), dist, { recursive: true });
const server = createServer((request, response) => {
  const path = decodeURIComponent(new URL(request.url, 'http://localhost').pathname);
  const file = resolve(dist, path === '/' ? 'index.html' : path.slice(1));
  try {
    assert.ok(file.startsWith(dist + sep));
    const body = readFileSync(file);
    response.writeHead(200, { 'Content-Type': MIME[extname(file)] ?? 'application/octet-stream' }).end(body);
  } catch {
    response.writeHead(404).end();
  }
});
await new Promise((done) => server.listen(0, 'localhost', done));
const origin = `http://localhost:${server.address().port}`;
const port = await new Promise((done) => {
  const probe = createServer().listen(0, '127.0.0.1', () => {
    const { port } = probe.address();
    probe.close(() => done(port));
  });
});
const api = `http://localhost:${port}`;

let browser;
const problems = [];
const profiles = {};
/** Opens TC Space. The first visit of a device pairs it by hand; later ones use what the page saved. */
async function visit(device, token) {
  const context = await browser.newContext({
    locale: 'ja-JP', storageState: profiles[device],
    viewport: device === 'phone' ? { width: 412, height: 915 } : { width: 1280, height: 800 },
  });
  const page = await context.newPage();
  page.on('pageerror', (error) => problems.push(`${device}: ${error.message}`));
  await page.goto(`${origin}/?mode=real-space&debug`);
  await page.getByTestId('rs-start-simple').click();
  await page.waitForFunction(() => window.__tcRealSpace?.port.snapshot().view === 'simple');
  await page.getByTestId('cp-open').click();
  const at = (id) => page.getByTestId(`cp-${id}`);
  if (!profiles[device]) {
    await at('address').fill(api);
    await at('token').fill(token);
    await at('connect').click();
  }
  const status = () => at('panel').getAttribute('data-status');
  await until(`${device} connected`, async () => await status() === 'online', 20);
  profiles[device] ??= await context.storageState();
  // What the user reads: the shown link while connected.
  const mode = async () => (await status()) === 'online' ? at('panel').locator('.cp-link').getAttribute('data-mode') : status();
  return {
    page, at, mode,
    becomes: (wanted, seconds) => until(`${device}: ${wanted}`, async () => await mode() === wanted, seconds),
    spot: () => page.evaluate(() => window.__tcRealSpace.port.snapshot().spot),
    errand: () => at('errand').getAttribute('data-state'),
    async shot(name) {
      if (!opt.shots) return;
      mkdirSync(opt.shots, { recursive: true });
      await page.screenshot({ path: join(opt.shots, `${name}.png`) });
    },
    close: () => context.close(),
  };
}
const tasks = async () => (await json('board', 'task', 'ls', CHANNEL, '--all')).tasks;

let vm;
try {
  await cli('daemon', 'start');
  await cli('network', 'on');
  const set = (key, value) => cli('config', 'set', key, value);
  await set('ai.providers', JSON.stringify([{ id: 'local', label: 'e2e', base_url: opt['base-url'], api_key: '', enabled: true }]));
  await set('ai.default_ref', JSON.stringify({ provider_id: 'local', model: opt.model }));
  await set('ai.api_listen', `127.0.0.1:${port}`);
  await set('companion.allowed_origins', JSON.stringify([origin]));
  await set('vm.accel', opt.accel);
  const aiOrigins = await cli('config', 'get', 'ai.api_allowed_origins');
  assert.ok(!aiOrigins.includes('localhost'), aiOrigins);

  const { vm: guest } = await json('vm', 'create', '--template', 'openclaw', '--model', opt.model, '--board', CHANNEL);
  vm = guest.server_id;
  report.accel = guest.accel;
  const { id } = await json('companion', 'create', 'モチ', '--vm', vm);
  const pair = async (device) => (await json('companion', 'pair', id, '--device', device)).token;
  const tokens = { desk: await pair('desk'), phone: await pair('phone') };
  step('vm created', { accel: report.accel });

  browser = await chromium.launch({ args: ['--use-gl=angle', '--use-angle=swiftshader', '--enable-unsafe-swiftshader'] });
  let desk = await visit('desk', tokens.desk);
  assert.equal(await desk.mode(), 'request_only');
  assert.equal(await desk.at('say-input').isDisabled(), true);
  await desk.shot('1-request-only');
  const aiCall = await desk.page.evaluate((api) => fetch(`${api}/v1/models`).then((r) => `HTTP ${r.status}`, () => 'blocked'), api);
  assert.equal(aiCall, 'blocked', 'the page must not reach the AI API');
  step('request only in the TC Space page, AI API refused to it');
  await desk.becomes('live', 1800);
  step('page became live without any input');

  let phone = await visit('phone', tokens.phone);
  await desk.at('memo').fill(MEMO);
  await desk.at('prepare').click();
  await desk.at('confirm').waitFor();
  await phone.at('confirm').waitFor();
  assert.ok((await desk.at('preview').textContent()).includes(MEMO));
  // The resident goes to the lamp on one screen and stands there on the other.
  await desk.at('close').click();
  await desk.page.getByTestId('rs-lamp').click();
  await until('lamp on both', async () => await desk.spot() === 'lamp' && await phone.spot() === 'lamp', 20);
  await phone.shot('1b-lamp');
  await desk.at('open').click();
  step('resident at the lamp on both screens');
  const errandId = await desk.at('errand').getAttribute('data-errand-id');
  assert.equal(await phone.at('errand').getAttribute('data-errand-id'), errandId);
  assert.equal((await tasks()).length, 0, 'nothing is sent before the confirmation');
  await desk.shot('2-confirm');
  await desk.at('confirm').dblclick();
  await until('errand handed over', async () => ['waiting', 'working'].includes(await phone.errand()), 20);
  assert.equal((await tasks()).length, 1);
  await phone.shot('3-errand');
  await Promise.all([desk.close(), phone.close()]);
  step('memo confirmed in the page, both browsers closed');

  await until('finished task', async () => { await sleep(3000); return (await tasks())[0].status === 'done'; }, 2100);
  const [task] = await tasks();
  step('finished while no browser was open', { holder: task.holder });
  [desk, phone] = await Promise.all([visit('desk', tokens.desk), visit('phone', tokens.phone)]);
  for (const screen of [desk, phone]) {
    assert.equal(await screen.at('envelope').count(), 1);
    assert.equal(await screen.at('envelope').getAttribute('data-envelope-id'), errandId);
    assert.equal(await screen.at('envelope').getAttribute('data-opened'), 'false');
    assert.equal(await screen.at('envelope-result').count(), 0);
    assert.equal(await screen.spot(), 'lamp');
  }
  await phone.shot('4-envelope');
  const control = async (screen) => {
    if (await screen.at('takeover').count()) await screen.at('takeover').click();
  };
  await control(phone);
  await phone.at('envelope-open').click();
  for (const screen of [desk, phone]) {
    await screen.at('envelope-result').waitFor({ timeout: 15_000 });
    assert.equal((await screen.at('envelope-result').textContent()).trim(), task.result.trim());
    assert.equal(await screen.at('envelope-open').count(), 0);
  }
  await phone.shot('5-opened');
  step('one envelope on both screens, opened once', { result: task.result });

  const say = async (screen, text, count) => {
    await control(screen);
    await until('take over', async () => await screen.at('takeover').count() === 0, 10);
    await screen.at('say-input').fill(text);
    await screen.at('say').click();
    const last = screen.at('turn');
    await until('reply', async () => await last.count() === count && ['done', 'failed'].includes(await last.last().getAttribute('data-state')), 720);
    assert.equal(await last.last().getAttribute('data-state'), 'done');
    return last.last().locator('.cp-preview').textContent();
  };
  const replies = [await say(desk, 'Remember this code word: marzipan. Reply with OK.', 1)];
  // A small model may miss the question. The word is in none of them.
  do replies.push(await say(phone, 'What is the code word I told you? Reply with the word only.', replies.length + 1));
  while (!/marzipan/i.test(replies.at(-1)) && replies.length < 4);
  step('conversation from both screens', { replies });
  assert.match(replies.at(-1), /marzipan/i);

  // From here nobody touches the pages. They only wait.
  const both = (mode, seconds) => Promise.all([desk, phone].map((screen) => screen.becomes(mode, seconds)));
  await sleep(30_000);
  let action = cli('vm', 'stop', vm);
  let shown = await both('request_only', 60);
  await action;
  await desk.shot('6-stopped');
  step('waiting pages show the stop', { seconds_after_command: shown, text: await desk.at('panel').locator('.cp-state').textContent() });
  await cli('vm', 'start', vm);
  shown = await both('live', 1200);
  step('waiting pages show the return', { seconds_after_start: shown });

  // Only the QEMU whose command line or working directory is in this run's state.
  const pids = readdirSync('/proc').filter((pid) => {
    try {
      return /^\d+$/.test(pid) && readFileSync(`/proc/${pid}/comm`, 'utf8').startsWith('qemu')
        && (readlinkSync(`/proc/${pid}/cwd`).startsWith(root) || readFileSync(`/proc/${pid}/cmdline`, 'utf8').includes(root));
    } catch {
      return false;
    }
  }).map(Number);
  assert.equal(pids.length, 1, 'exactly this test\'s VM process');
  process.kill(pids[0], 'SIGKILL');
  shown = await both('request_only', 90);
  step('waiting pages show a crash', { seconds_after_kill: shown });

  await cli('daemon', 'stop');
  shown = await both('offline', 60);
  await cli('daemon', 'start');
  const back = await both('request_only', 120);
  step('waiting pages show the daemon stop and return', { seconds_after_stop: shown, seconds_after_start: back });

  const board = await json('board', 'ls', CHANNEL);
  assert.equal(board.threads.length, 1);
  assert.equal((await tasks()).length, 1);
  assert.ok(!JSON.stringify([board, await tasks()]).toLowerCase().match(/marzipan|lamp/));
  assert.deepEqual(problems, []);
  step('one task, no conversation on the Board, no page errors');
  report.passed = true;
} catch (error) {
  report.passed = false;
  report.error = error.message;
  console.error(error, problems);
  process.exitCode = 1;
} finally {
  await browser?.close();
  server.close();
  if (vm) {
    await cli('vm', 'stop', vm).catch(() => {});
    await cli('vm', 'rm', vm).catch((error) => console.error(error.message));
  }
  await cli('daemon', 'stop').catch((error) => console.error(error.message));
  rmSync(root, { recursive: true, force: true });
  if (opt.out) writeFileSync(opt.out, `${JSON.stringify(report, null, 2)}\n`);
  console.log(report.passed ? 'PASS' : 'FAIL');
}
