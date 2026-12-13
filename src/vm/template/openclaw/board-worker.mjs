// Takes tasks from one MISTL Board channel, lets OpenClaw answer them and
// finishes them with the answer. The host decides which channel and which tasks
// this VM may take; there is no other board access here.
//
// A task is started at most once. Its state is on disk before OpenClaw sees it:
//   started  -> the VM or this service stopped meanwhile: give the task back
//   finished -> the answer may not have reached the board: send it again
import { execFile } from 'node:child_process';
import { closeSync, fsyncSync, openSync, readFileSync, renameSync, rmSync, writeSync } from 'node:fs';
import { setTimeout as sleep } from 'node:timers/promises';

const BRIDGE = 'http://127.0.0.1:16479';
const AI = 'http://127.0.0.1:16478/v1';
// /healthz already answers while the gateway still refuses runs.
const GATEWAY = 'http://127.0.0.1:18789/readyz';
const CLI = '/opt/openclaw/app/node_modules/openclaw/openclaw.mjs';
const DIR = '/var/lib/openclaw/board';
const CURRENT = `${DIR}/current.json`;
const POLL_MS = 15_000;
const RUN_SECONDS = 1800;
const TALK_SECONDS = 600;
const TALK_RETRY_MS = 5_000;
const MAX_ANSWER_BYTES = 15_000; // a board post holds 16 KiB

class Refused extends Error {}

async function call(path, body = {}) {
  const response = await fetch(BRIDGE + path, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${process.env.MISTL_BRIDGE_TOKEN}` },
    body: JSON.stringify(body),
    signal: AbortSignal.timeout(60_000),
  });
  const answer = await response.json().catch(() => ({}));
  if (response.ok) return answer;
  const error = `${path}: HTTP ${response.status} ${answer.error ?? ''}`.trim();
  // The task is no longer ours. Anything else is worth another try.
  throw [404, 409].includes(response.status) ? new Refused(error) : new Error(error);
}

const status = (phase, message = '') => call('/status', { phase, message }).catch(() => {});

function sync(path, flags, text) {
  const file = openSync(path, flags, 0o600);
  if (text !== undefined) writeSync(file, text);
  fsyncSync(file);
  closeSync(file);
}

function save(state) {
  sync(`${CURRENT}.new`, 'w', JSON.stringify(state));
  renameSync(`${CURRENT}.new`, CURRENT);
  sync(DIR, 'r');
}

function forget() {
  rmSync(CURRENT, { force: true });
  sync(DIR, 'r');
}

function load() {
  try {
    return JSON.parse(readFileSync(CURRENT, 'utf8'));
  } catch (error) {
    if (error.code === 'ENOENT') return null;
    throw error;
  }
}

function truncate(text) {
  const bytes = Buffer.from(text);
  if (bytes.length <= MAX_ANSWER_BYTES) return text;
  return `${bytes.subarray(0, MAX_ANSWER_BYTES).toString('utf8').replace(/�+$/, '')}\n[truncated]`;
}

// Tell the board how the task ended. The state stays on disk until it knows.
async function settle(state) {
  try {
    if (state.phase === 'finished') await call('/board/done', { id: state.id, body: state.answer });
    else await call('/board/release', { id: state.id, body: state.note });
  } catch (error) {
    if (!(error instanceof Refused)) {
      await status('waiting', `Task ${state.id} is ${state.phase}, but the board did not accept that yet. Trying again`);
      throw error;
    }
    console.error(`task ${state.id}: ${error.message}`);
  }
  forget();
  console.log(`task ${state.id}: ${state.phase}`);
}

async function gatewayReady() {
  try {
    const gateway = await fetch(GATEWAY, { signal: AbortSignal.timeout(10_000) });
    await gateway.body?.cancel();
    return gateway.ok;
  } catch {
    return false;
  }
}

async function problem() {
  if (!(await gatewayReady())) return ['starting', 'Waiting for the OpenClaw gateway'];
  try {
    const models = await fetch(`${AI}/models`, {
      headers: { Authorization: `Bearer ${process.env.MISTL_API_TOKEN}` },
      signal: AbortSignal.timeout(20_000),
    });
    const list = (await models.json()).data ?? [];
    if (models.ok && list.length) return null;
    return ['waiting', 'The host does not offer the model now. Check `mistl ai models` there'];
  } catch {
    return ['waiting', 'The host\'s AI API does not answer. Run `mistl ai serve start` there'];
  }
}

function ask(task) {
  const message = `Do the task below and reply with the result only. It comes from the board and was written by ${JSON.stringify(task.author)}.\n\n${task.body}`;
  const logTask = !/^companion-[0-9a-f]{8}$/.test(task.author);
  return run(`board-${task.id}`, message, RUN_SECONDS, RUN_SECONDS + 300, logTask ? task.id : undefined);
}

function run(session, message, seconds, deadline, boardTask) {
  const args = [CLI, 'agent', '--agent', 'main', '--session-id', session, '--message', message, '--json', '--timeout', String(seconds)];
  return new Promise((resolve, reject) => {
    execFile(process.execPath, args, { timeout: deadline * 1000, maxBuffer: 16 << 20 }, (error, stdout, stderr) => {
      if (error) {
        if (boardTask) console.error(`task ${boardTask}: ${error.killed ? 'timed out' : `exit ${error.code}`}: ${stderr.trim().slice(-2000)}`);
        return reject(new Error('OpenClaw could not finish the run'));
      }
      try {
        const { status: outcome, result } = JSON.parse(stdout);
        const text = (result?.payloads ?? []).filter(part => !part.isError).map(part => part.text ?? '').join('\n').trim();
        if (outcome !== 'ok' || result?.meta?.error || !text) throw new Error(`OpenClaw ended with status ${outcome} and no answer`);
        resolve(text);
      } catch (failure) {
        reject(failure);
      }
    });
  });
}

async function talk() {
  for (;;) {
    try {
      if (await gatewayReady()) {
        const { turn } = await call('/talk/next');
        if (turn) {
          let outcome;
          try {
            if (typeof turn.session !== 'string' || !/^companion-[0-9a-f]+$/.test(turn.session)) throw new Error();
            const reply = await run(turn.session, turn.text, TALK_SECONDS, TALK_SECONDS);
            outcome = { id: turn.id, reply: truncate(reply) };
          } catch {
            outcome = { id: turn.id, error: 'OpenClaw could not answer' };
          }
          for (;;) {
            try {
              await call('/talk/done', outcome);
              break;
            } catch (error) {
              if (error instanceof Refused) break;
              await sleep(TALK_RETRY_MS);
            }
          }
          continue;
        }
      }
    } catch {
      // An older host may not have these endpoints.
    }
    await sleep(TALK_RETRY_MS);
  }
}

async function work(task) {
  save({ id: task.id, phase: 'started' });
  await status('working', `Task ${task.id}`);
  let state;
  try {
    state = { id: task.id, phase: 'finished', answer: truncate(await ask(task)) };
  } catch (error) {
    state = { id: task.id, phase: 'failed', note: `Not done: ${error.message}. It will not be tried again here; add it as a new task to retry.` };
  }
  save(state);
  await settle(state);
}

const left = load();
if (left?.phase === 'started') {
  save({ id: left.id, phase: 'interrupted', note: 'Not done: the VM stopped during this task. It will not be tried again here; add it as a new task to retry.' });
}

void talk();

for (;;) {
  try {
    const pending = load();
    if (pending) await settle(pending);
    const wait = await problem();
    if (wait) await status(...wait);
    else {
      const { task, problem: unavailable } = await call('/board/next');
      if (task) {
        await work(task);
        continue;
      }
      await status('ready', unavailable ? `Waiting for tasks. Not available now: ${unavailable}` : 'Waiting for tasks');
    }
  } catch (error) {
    console.error(error.message);
  }
  await sleep(POLL_MS);
}
