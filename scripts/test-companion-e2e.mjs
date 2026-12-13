// Live companion flow (docs/companion.md) against a real OpenClaw template VM:
// hand over one memo, close both screens, come back, open the envelope, talk,
// restart the daemon and VM. Nothing is simulated. Everything lives in an
// isolated state directory that is removed afterwards.
//
// Needs QEMU, network access for the installation, and an OpenAI-compatible
// endpoint on this machine:
//   node scripts/test-companion-e2e.mjs --base-url http://127.0.0.1:11434/v1 --model qwen2.5:1.5b
// Options: --bin PATH, --accel kvm|tcg (default auto), --keep, --out FILE,
// --interrupt: also stop the VM during an errand, and hand one over while it starts
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { parseArgs, promisify } from 'node:util';

const { values: opt } = parseArgs({ options: {
  'base-url': { type: 'string' }, model: { type: 'string' }, bin: { type: 'string', default: 'target/debug/mistl' },
  accel: { type: 'string', default: 'auto' }, keep: { type: 'boolean', default: false },
  interrupt: { type: 'boolean', default: false }, out: { type: 'string' },
} });
if (!opt['base-url'] || !opt.model) {
  console.error('usage: test-companion-e2e.mjs --base-url URL --model MODEL [--bin PATH] [--accel kvm|tcg] [--interrupt] [--keep] [--out FILE]');
  process.exit(2);
}

const ORIGIN = 'https://app.example.test';
const CHANNEL = 'companion-e2e';
const MEMO = 'Fictional memo. On Tuesday the paper whale visits the moon bakery. Bring two blue buttons. The door opens at nine.';
const root = mkdtempSync(join(tmpdir(), 'mistl-companion-e2e-'));
const started = Date.now();
const report = { simulated: false, model: opt.model, steps: [] };
const step = (name, detail = {}) => {
  const entry = { name, at_s: Math.round((Date.now() - started) / 1000), ...detail };
  report.steps.push(entry);
  console.log(JSON.stringify(entry));
};

const run = promisify(execFile);
const cli = async (...args) => (await run(resolve(opt.bin),
  ['--state-dir', join(root, 'state'), '--instance', 'companion-e2e', '--no-tray', ...args],
  { maxBuffer: 16 << 20, timeout: 300_000 })).stdout.trim();
const json = async (...args) => JSON.parse(await cli(...args, '--json'));

const port = await new Promise((done) => {
  const server = createServer().listen(0, '127.0.0.1', () => {
    const { port } = server.address();
    server.close(() => done(port));
  });
});

async function request(token, path, body) {
  const response = await fetch(`http://127.0.0.1:${port}/companion/v1/${path}`, {
    method: body ? 'POST' : 'GET',
    headers: { Origin: ORIGIN, Authorization: `Bearer ${token}`, ...(body && { 'Content-Type': 'application/json' }) },
    body: body && JSON.stringify(body),
    signal: AbortSignal.timeout(40_000),
  });
  assert.equal(response.headers.get('access-control-allow-origin'), ORIGIN);
  return { status: response.status, ...(await response.json()) };
}
async function ok(token, path, body) {
  const answer = await request(token, path, body);
  assert.equal(answer.status, 200, `${path}: ${JSON.stringify(answer.error)}`);
  return answer;
}
async function until(what, check, minutes) {
  const end = Date.now() + minutes * 60_000;
  for (;;) {
    const value = await check().catch((error) => { if (Date.now() > end) throw error; });
    if (value) return value;
    assert.ok(Date.now() < end, `timed out: ${what}`);
    await sleep(3000);
  }
}
const tasks = async () => (await json('board', 'task', 'ls', CHANNEL, '--all')).tasks;
const live = (token) => until('live VM', async () => (await ok(token, 'state')).link.mode === 'live', 30);

async function say(token, text) {
  const id = randomUUID();
  const { version } = await ok(token, 'control', { action: 'take', force: true });
  const body = { version, id, text };
  await ok(token, 'conversation', body);
  await ok(token, 'conversation', body); // a retry after a lost response
  const turn = await until('reply', async () => {
    const found = (await ok(token, 'state')).conversation.filter((t) => t.id === id);
    assert.equal(found.length, 1);
    return ['done', 'failed'].includes(found[0].state) && found[0];
  }, 12);
  assert.equal(turn.state, 'done', turn.error);
  return turn;
}

/** A small model may miss the question, so it gets three tries. The word is in none of them. */
async function recall(token, question) {
  const replies = [];
  do replies.push((await say(token, question)).reply);
  while (!/marzipan/i.test(replies.at(-1)) && replies.length < 3);
  return replies;
}

let vm;
try {
  await cli('daemon', 'start');
  await cli('network', 'on');
  const set = (key, value) => cli('config', 'set', key, value);
  await set('ai.providers', JSON.stringify([{ id: 'local', label: 'e2e', base_url: opt['base-url'], api_key: '', enabled: true }]));
  await set('ai.default_ref', JSON.stringify({ provider_id: 'local', model: opt.model }));
  await set('ai.api_listen', `127.0.0.1:${port}`);
  await set('companion.allowed_origins', JSON.stringify([ORIGIN]));
  await set('vm.accel', opt.accel);

  const { vm: guest } = await json('vm', 'create', '--template', 'openclaw', '--model', opt.model, '--board', CHANNEL);
  vm = guest.server_id;
  report.accel = guest.accel;
  step('vm created', { accel: report.accel });
  const { id } = await json('companion', 'create', 'Mochi', '--vm', vm);
  const desk = (await json('companion', 'pair', id, '--device', 'desk')).token;
  const phone = (await json('companion', 'pair', id, '--device', 'phone')).token;

  let state = await ok(desk, 'control', { action: 'take' });
  assert.equal(state.link.mode, 'request_only');
  assert.equal((await ok(phone, 'state')).companion.id, state.companion.id);
  const refused = await request(desk, 'conversation', { version: state.version, id: randomUUID(), text: 'Hello' });
  assert.deepEqual([refused.status, refused.error.code], [503, 'request_only']);
  assert.equal((await request('mcd_wrong', 'state')).status, 401);
  step('request only while the VM starts', { reason: state.link.reason });
  await live(desk);
  step('vm live');

  state = await ok(desk, 'control', { action: 'take' });
  assert.equal((await request(phone, 'errand', { version: state.version, memo: MEMO })).error.code, 'control_required');
  state = await ok(desk, 'errand', { version: state.version, memo: MEMO });
  assert.equal(state.errand.state, 'draft');
  assert.equal((await tasks()).length, 0, 'nothing is sent before the confirmation');
  const confirm = { version: state.version, id: state.errand.id, digest: state.errand.preview.digest };
  await Promise.all([1, 2, 3].map(() => ok(desk, 'errand/confirm', confirm)));
  assert.equal((await tasks()).length, 1, 'three confirmations, one task');
  step('memo handed over');

  state = await ok(desk, 'control', { action: 'take' });
  assert.equal(state.spot, 'seat');
  assert.equal((await request(phone, 'spot', { version: state.version, spot: 'lamp' })).error.code, 'control_required');
  const waiting = ok(phone, `state?after=${state.version}&wait=25`);
  await ok(desk, 'spot', { version: state.version, spot: 'lamp' });
  assert.equal((await waiting).spot, 'lamp');
  step('spot moved on one device, seen by the other');

  // Both screens are closed from here: no Companion API request until it is done.
  const [task] = await until('finished task', async () => {
    const list = await tasks();
    return list[0].status === 'done' && list;
  }, 35);
  step('finished with both screens closed', { holder: task.holder });

  const [a, b] = await Promise.all([ok(phone, 'state'), ok(desk, 'state')]);
  assert.equal(a.errand.state, 'done', a.errand.error);
  assert.deepEqual(a.envelope, b.envelope);
  assert.deepEqual([a.envelope.id, a.envelope.result, a.envelope.opened], [a.errand.id, task.result, false]);
  assert.equal(a.envelope.source.kind, 'openclaw-vm');
  step('same single envelope on both screens', { result: a.envelope.result });

  assert.equal((await request(phone, 'envelope/open', { version: a.version, id: a.envelope.id })).error.code, 'control_required');
  state = await ok(phone, 'control', { action: 'take', force: true });
  const open = { version: state.version, id: state.envelope.id };
  state = await ok(phone, 'envelope/open', open);
  const again = await ok(desk, 'envelope/open', open);
  assert.equal(again.envelope.opened_ms, state.envelope.opened_ms);
  step('opened once');

  const first = await say(desk, 'Remember this code word: marzipan. Reply with OK.');
  const second = await recall(phone, 'What is the code word I told you? Reply with the word only.');
  step('conversation from both devices', { replies: [first.reply, ...second] });
  assert.match(second.at(-1), /marzipan/i, 'the second device continues the same Gateway session');

  await cli('daemon', 'restart');
  const restarted = await until('API after restart', async () => ok(phone, 'state'), 5);
  assert.deepEqual(restarted.envelope, again.envelope);
  assert.equal(restarted.spot, 'lamp');
  step('daemon and VM restarted', { link: restarted.link.mode });
  await live(phone);
  const third = await recall(phone, 'Once more: what is the code word? Reply with the word only.');
  step('conversation after the restart', { replies: third });
  assert.match(third.at(-1), /marzipan/i);

  const board = await json('board', 'ls', CHANNEL);
  assert.equal(board.threads.length, 1);
  assert.equal((await tasks()).length, 1);
  assert.ok(!JSON.stringify([board, await tasks()]).toLowerCase().match(/marzipan|lamp/));
  state = await ok(desk, 'state');
  assert.deepEqual([state.envelope, state.conversation.length], [again.envelope, 1 + second.length + third.length]);
  await assert.rejects(cli('board', 'share', CHANNEL, '--net', 'none'));
  step('one task, one envelope, no conversation on the Board');

  if (opt.interrupt) {
    const handOver = async () => {
      let s = await ok(desk, 'control', { action: 'take', force: true });
      s = await ok(desk, 'errand', { version: s.version, memo: MEMO });
      assert.equal(s.envelope, null);
      return ok(desk, 'errand/confirm', { version: s.version, id: s.errand.id, digest: s.errand.preview.digest });
    };
    const ended = () => until('end of the errand', async () => {
      const s = await ok(desk, 'state');
      return ['done', 'failed'].includes(s.errand.state) && s;
    }, 35);
    const lost = (await handOver()).errand.id;
    await until('errand in the VM', async () => (await ok(desk, 'state')).errand.state === 'working', 5);
    await cli('vm', 'stop', vm);
    assert.equal((await ok(desk, 'state')).link.mode, 'request_only');
    await cli('vm', 'start', vm);
    state = await ended();
    assert.deepEqual([state.errand.id, state.errand.state, state.envelope], [lost, 'failed', null]);
    step('VM stopped during an errand: failed, no envelope', { error: state.errand.error });

    await cli('vm', 'stop', vm);
    state = await handOver();
    assert.deepEqual([state.link.mode, state.errand.state], ['request_only', 'waiting']);
    step('handed over while the VM is stopped', { reason: state.link.reason });
    await cli('vm', 'start', vm);
    state = await ended();
    assert.deepEqual([state.errand.state, state.envelope?.id, state.envelope?.opened], ['done', state.errand.id, false]);
    step('answered after the VM started', { result: state.envelope.result });
  }
  report.passed = true;
} catch (error) {
  report.passed = false;
  report.error = error.message;
  if (vm) report.serial = (await cli('vm', 'logs', vm).catch(() => '')).slice(-1500);
  console.error(error);
  process.exitCode = 1;
} finally {
  if (!opt.keep) {
    if (vm) await cli('vm', 'stop', vm).then(() => cli('vm', 'rm', vm)).catch((error) => console.error(error.message));
    await cli('daemon', 'stop').catch((error) => console.error(error.message));
    rmSync(root, { recursive: true, force: true });
  } else console.log(`kept: ${root}`);
  if (opt.out) writeFileSync(opt.out, `${JSON.stringify(report, null, 2)}\n`);
  console.log(report.passed ? 'PASS' : 'FAIL');
}
