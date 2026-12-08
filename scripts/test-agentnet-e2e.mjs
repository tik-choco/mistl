// Live check of the two-PC AgentNet demo (docs/agentnet-demo.md) with two
// isolated daemons on ONE machine. It follows the guide's commands in order:
//   PC A offers `translate`, PC B offers `summarize`, both on a private
//   network. Each side sees the other's card, A asks B for a summary, B asks
//   A for a translation, and both check the signed agreements.
// Every run starts from empty state, so the times are first-run times without
// the human part (reading, typing, passing the DID and the invite).
//
// Each PC uses its own stub model by default, which proves that the work ran
// on the other side. Pass --base-url and --model for a real OpenAI-compatible
// endpoint. The check then only requires a non-empty answer; read the outputs
// in the report to judge them. A key can be given in MISTL_DEMO_API_KEY.
//
// Nothing outside a temp directory is written, and only daemons this script
// started are stopped. The daemons find each other through the normal
// signaling path, so the machine needs network access.
//
// Usage:
//   node scripts/test-agentnet-e2e.mjs [--bin target/debug/mistl] [--runs 1]
//        [--base-url http://127.0.0.1:11434/v1 --model ID] [--out report.json]
// Prints a JSON report on stdout (progress on stderr). Exits 0 only when every
// run passed. Failed runs stay in the report with the stage they stopped at.
import { execFile } from 'node:child_process';
import { existsSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import http from 'node:http';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { parseArgs } from 'node:util';
import { redact } from './web-host-e2e-report.mjs';

// Keep in step with docs/agentnet-demo.md and docs/agentnet-demo.ja.md.
const TRANSLATE = {
  id: 'translate',
  desc: 'Translate the text into Japanese. Return only the translation.',
  executor: 'agent',
};
const SUMMARIZE = {
  id: 'summarize',
  desc: 'Summarize the text in one sentence. Return only the summary.',
  executor: 'agent',
};
const SUMMARIZE_INPUT = 'Use the first half hour on Saturday for the desk garden labels. After that, move the books and check the shelf. If there is time left, sketch a bookmark. The bookmark can wait until Sunday.';
const TRANSLATE_INPUT = 'Make the garden labels first on Saturday.';

const STAGES = [
  'start', // both daemons answer
  'configure', // model and one capability on each PC, AgentNet on
  'connect', // external connections on, both daemons restarted
  'join', // A creates the network and invites B's DID, B joins
  'discover', // each side lists the other's card and capability
  'a_asks_b', // A: summarize, done by B
  'b_asks_a', // B: translate, done by A
  'agreements', // both journals hold both tasks and the signatures verify
];
const TEMP_PREFIX = 'mistl-agentnet-e2e-';
const START_TIMEOUT = 60_000;
const DISCOVER_TIMEOUT = 180_000; // peers first meet through signaling

const { values: opts } = parseArgs({
  options: {
    bin: { type: 'string', default: `target/debug/mistl${process.platform === 'win32' ? '.exe' : ''}` },
    runs: { type: 'string', default: '1' },
    'base-url': { type: 'string' },
    model: { type: 'string' },
    out: { type: 'string' },
  },
});
const runs = Number(opts.runs);
if (!Number.isInteger(runs) || runs < 1 || runs > 50) throw new Error('--runs must be 1..50');
if (Boolean(opts['base-url']) !== Boolean(opts.model)) throw new Error('pass --base-url and --model together');
const bin = path.resolve(opts.bin);
if (!existsSync(bin)) throw new Error(`mistl binary not found: ${bin} (build it, or pass --bin)`);

const apiKey = process.env.MISTL_DEMO_API_KEY ?? '';
const clean = (text, root) => {
  const out = redact(text, { tempRoot: root });
  return (apiKey ? out.split(apiKey).join('***') : out)
    .replace(/agentnet1\.[\w-]+/g, '<invite>')
    .replace(/did:key:\w+/g, '<did>');
};
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const t0 = Date.now();
const log = message => process.stderr.write(`[${((Date.now() - t0) / 1000).toFixed(1)}s] ${message}\n`);

function check(condition, message) {
  if (!condition) throw new Error(message);
}

async function waitFor(what, probe, ms) {
  const deadline = Date.now() + ms;
  let last;
  while (Date.now() < deadline) {
    try {
      const value = await probe();
      if (value) return value;
    } catch (error) {
      last = error;
    }
    await sleep(300);
  }
  throw new Error(`timed out after ${ms / 1000}s waiting for ${what}${last ? ` (last: ${last.message})` : ''}`);
}

// A stub chat endpoint. It answers `<pc> did <capability>`, taking the
// capability from the system prompt the executing daemon sends.
const STUB_MODEL = 'demo-stub';
function stubModel(pc, req, res) {
  let body = '';
  req.setEncoding('utf8');
  req.on('data', chunk => { body += chunk; });
  req.on('end', () => {
    if (!req.url.endsWith('/chat/completions')) {
      res.setHeader('content-type', 'application/json');
      res.end(JSON.stringify({ object: 'list', data: [{ id: STUB_MODEL, object: 'model' }] }));
      return;
    }
    const request = JSON.parse(body);
    const cap = /Capability id: ([\w-]+)/.exec(JSON.stringify(request.messages))?.[1];
    const content = `${pc} did ${cap}`;
    const base = { id: 'stub', created: 0, model: STUB_MODEL };
    if (request.stream) {
      res.setHeader('content-type', 'text/event-stream');
      const chunk = (delta, finish_reason) =>
        res.write(`data: ${JSON.stringify({ ...base, object: 'chat.completion.chunk', choices: [{ index: 0, delta, finish_reason }] })}\n\n`);
      chunk({ role: 'assistant', content }, null);
      chunk({}, 'stop');
      res.end('data: [DONE]\n\n');
    } else {
      res.setHeader('content-type', 'application/json');
      res.end(JSON.stringify({ ...base, object: 'chat.completion', choices: [{ index: 0, message: { role: 'assistant', content }, finish_reason: 'stop' }] }));
    }
  });
}

async function startStub(pc) {
  const server = http.createServer((req, res) => stubModel(pc, req, res));
  await new Promise((resolve, reject) => server.once('error', reject).listen(0, '127.0.0.1', resolve));
  return server;
}

class Pc {
  constructor(root, name) {
    this.root = root;
    this.name = name;
    this.started = false;
  }

  run(args, timeout = 30_000) {
    const argv = ['--state-dir', this.root, '--instance', `demo-${this.name.toLowerCase()}`, '--no-tray', ...args];
    return new Promise((resolve, reject) => {
      execFile(bin, argv, { encoding: 'utf8', windowsHide: true, timeout }, (error, stdout, stderr) => {
        if (!error) return resolve(stdout.trim());
        // Name only the subcommand: the arguments can hold a key or an invite.
        const why = stderr.split('\n').filter(line => line.startsWith('error:')).join(' ') || `exit ${error.code ?? error.signal}`;
        reject(new Error(`PC ${this.name}: mistl ${args.slice(0, 2).join(' ')}: ${clean(why, this.root)}`));
      });
    });
  }

  async json(...args) {
    return JSON.parse(await this.run(args, 90_000));
  }

  set(key, value) {
    return this.run(['config', 'set', key, typeof value === 'string' ? value : JSON.stringify(value)]);
  }
}

// ---- One run ----

let active = null; // { root, pcs, stubs }, for cleanup on Ctrl-C
let interrupted = false;

async function demoRun(index) {
  const root = mkdtempSync(path.join(tmpdir(), TEMP_PREFIX));
  const a = new Pc(root, 'A');
  const b = new Pc(root, 'B');
  const pcs = [a, b];
  const stubs = [];
  active = { root, pcs, stubs };
  const begun = Date.now();
  const result = { run: index, ok: false, first_result_ms: null, both_results_ms: null, failed_stage: null, error: null, stages_ms: {}, outputs: {} };
  const stage = async (name, work) => {
    const start = Date.now();
    result.failed_stage = name;
    await work();
    result.stages_ms[name] = Date.now() - start;
    result.failed_stage = null;
    log(`run ${index}: ${name} ok (${result.stages_ms[name]} ms)`);
  };
  let net;
  const tasks = [];
  const ask = async (caller, provider, cap, input) => {
    const reply = await caller.json('agentnet', 'call', cap, input, '--net', net, '--timeout', '60');
    check(reply.from === provider.did, `${cap} was answered by an unexpected node`);
    check(typeof reply.output === 'string' && reply.output.trim(), `${cap} returned an empty answer`);
    if (!opts.model) check(reply.output === `${provider.name} did ${cap}`, `${cap} did not run on PC ${provider.name}'s model: ${reply.output}`);
    result.outputs[cap] = clean(reply.output, root);
    tasks.push({ task: reply.task, caller });
  };

  try {
    await stage('start', async () => {
      for (const pc of pcs) {
        // A release build registers itself to start at login on its first run.
        await pc.run(['autostart', 'disable']);
        pc.started = true;
        await pc.run(['daemon', 'start'], START_TIMEOUT);
      }
    });

    await stage('configure', async () => {
      for (const [pc, cap] of [[a, TRANSLATE], [b, SUMMARIZE]]) {
        let baseUrl = opts['base-url'];
        if (!baseUrl) {
          const stub = await startStub(pc.name);
          stubs.push(stub);
          baseUrl = `http://127.0.0.1:${stub.address().port}/v1`;
        }
        const model = opts.model ?? STUB_MODEL;
        await pc.set('ai.providers', [{ id: 'demo-http', label: 'Demo', base_url: baseUrl, api_key: apiKey, enabled: true, models: [model] }]);
        await pc.set('ai.default_ref', { provider_id: 'demo-http', model });
        await pc.set('agentnet.name', `PC ${pc.name}`);
        await pc.set('agentnet.global', 'false');
        await pc.set('agentnet.caps', [cap]);
        await pc.set('agentnet.enabled', 'true');
      }
    });

    await stage('connect', async () => {
      for (const pc of pcs) await pc.run(['network', 'on']);
      for (const pc of pcs) {
        await waitFor(`PC ${pc.name} to restart with connections on`, async () =>
          (await pc.json('daemon', 'status')).network?.state === 'on' && (await pc.json('agentnet', 'status')).enabled, START_TIMEOUT);
      }
    });

    await stage('join', async () => {
      for (const pc of pcs) pc.did = (await pc.json('key', 'did')).did;
      net = (await a.json('agentnet', 'net', 'create', 'demo')).net;
      const invite = await a.run(['agentnet', 'net', 'invite', net, '--did', b.did, '--ttl', '86400']);
      check((await b.json('agentnet', 'net', 'join', invite)).net === net, 'PC B joined a different network');
    });

    await stage('discover', async () => {
      for (const [pc, peer, cap] of [[a, b, SUMMARIZE], [b, a, TRANSLATE]]) {
        const card = await waitFor(`PC ${pc.name} to list PC ${peer.name}`, async () =>
          (await pc.json('agentnet', 'peers', '--net', net)).peers.find(card => card.did === peer.did), DISCOVER_TIMEOUT);
        check(card.name === `PC ${peer.name}`, 'the peer card has an unexpected name');
        check(card.caps.length === 1 && card.caps[0].id === cap.id && card.caps[0].desc === cap.desc, `PC ${peer.name}'s card does not describe ${cap.id}`);
      }
    });

    await stage('a_asks_b', () => ask(a, b, SUMMARIZE.id, SUMMARIZE_INPUT));
    result.first_result_ms = Date.now() - begun;
    await stage('b_asks_a', () => ask(b, a, TRANSLATE.id, TRANSLATE_INPUT));
    result.both_results_ms = Date.now() - begun;

    await stage('agreements', async () => {
      for (const pc of pcs) {
        // The provider records the outcome when the caller's ack arrives.
        const records = await waitFor(`PC ${pc.name} to record both results`, async () => {
          const { agreements } = await pc.json('agentnet', 'agreements', '--net', net);
          return agreements.length === tasks.length && agreements.every(r => r.outcome?.kind === 'result') && agreements;
        }, 15_000);
        for (const { task, caller } of tasks) {
          const record = records.find(r => r.task === task);
          check(record?.role === (caller === pc ? 'caller' : 'provider'), `PC ${pc.name} recorded an unexpected role`);
          const file = path.join(root, `agreement-${pc.name}.json`);
          writeFileSync(file, JSON.stringify(record));
          const verified = await pc.json('agentnet', 'verify-agreement', file);
          check(verified.signatures_verified && verified.terms_verified, `PC ${pc.name} could not verify an agreement`);
        }
      }
    });
    result.ok = true;
  } catch (error) {
    result.error = clean(error.message, root);
    log(`run ${index}: stopped at ${result.failed_stage}: ${result.error}`);
  } finally {
    await cleanup();
  }
  return result;
}

// Stop only this run's daemons, and remove only its own temp directory.
async function cleanup() {
  if (!active) return;
  const { root, pcs, stubs } = active;
  active = null;
  let stopped = true;
  for (const pc of pcs.filter(pc => pc.started)) {
    // `daemon status` never starts a daemon. Ask again if one was restarting.
    try {
      await waitFor(`PC ${pc.name} to stop`, async () => {
        try {
          await pc.run(['daemon', 'status']);
        } catch {
          await sleep(1000);
          return pc.run(['daemon', 'status']).then(() => false, () => true);
        }
        await pc.run(['daemon', 'stop']).catch(() => {});
        return false;
      }, 30_000);
    } catch (error) {
      stopped = false;
      log(`warning: ${error.message}; its state is kept in ${root}`);
    }
  }
  for (const stub of stubs) {
    stub.close();
    stub.closeAllConnections();
  }
  if (stopped) rmSync(root, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
}

// ---- Report ----

for (const signal of ['SIGINT', 'SIGTERM']) {
  process.once(signal, () => {
    log(`${signal}: cleaning up`);
    interrupted = true;
    cleanup().finally(() => process.exit(130));
  });
}

function stats(values) {
  if (!values.length) return null;
  const sorted = values.toSorted((x, y) => x - y);
  const mid = sorted.length >> 1;
  const median = sorted.length % 2 ? sorted[mid] : Math.round((sorted[mid - 1] + sorted[mid]) / 2);
  return { n: sorted.length, min: sorted[0], median, max: sorted.at(-1) };
}

const results = [];
for (let i = 1; i <= runs && !interrupted; i++) results.push(await demoRun(i));

const passed = results.filter(r => r.ok);
const report = {
  tool: 'test-agentnet-e2e',
  scope: 'one machine, two isolated instances, no human steps; not a result for separate PCs or networks',
  model: opts.model ?? 'built-in stub (one per PC)',
  environment: { os: process.platform, arch: process.arch, node: process.version },
  runs: results.length,
  passed: passed.length,
  success_rate: passed.length / results.length,
  // Times cover passed runs only. Each run's own times are under `results`.
  first_result_ms: stats(passed.map(r => r.first_result_ms)),
  both_results_ms: stats(passed.map(r => r.both_results_ms)),
  stages_ms: Object.fromEntries(STAGES.map(name => [name, stats(passed.map(r => r.stages_ms[name]))])),
  results,
};
const json = `${JSON.stringify(report, null, 2)}\n`;
if (opts.out) writeFileSync(opts.out, json);
process.stdout.write(json);
process.exitCode = passed.length === results.length ? 0 : 1;
