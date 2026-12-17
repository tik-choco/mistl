import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { once } from 'node:events';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { compare, completion, localUrl } from './bench-lm-ollama.mjs';

test('keep requests loopback-only and credentials out of URLs', () => {
  assert.equal(localUrl('http://127.0.0.1:3412/v1/').href, 'http://127.0.0.1:3412/v1/chat/completions');
  assert.equal(localUrl('http://[::1]:3412/v1').href, 'http://[::1]:3412/v1/chat/completions');
  for (const url of ['http://127.0.0.1.evil.test/v1', 'http://localhost/v1', 'https://127.0.0.1/v1',
    'http://x@127.0.0.1/v1', 'http://127.0.0.1/v1/?token=1', 'http://127.0.0.1/v1#fragment',
    'http://127.0.0.1/v1/rooms/test']) assert.throws(() => localUrl(url));
});

test('streams visible answer, authenticates locally and preserves usage/timing', async t => {
  let body, auth, route;
  const s = createServer(async (req, res) => {
    route = req.url;
    auth = req.headers.authorization;
    const chunks = [];
    for await (const c of req) chunks.push(c);
    body = JSON.parse(Buffer.concat(chunks));
    res.writeHead(200, { 'Content-Type': 'text/event-stream' });
    res.write(': hello\r\n\r\ndata: {"choices":[{"delta":{"role":"assistant"}}]}\r\n\r\n');
    res.write('data: {"choices":[{"delta":{"content":');
    res.write('"answer"},"finish_reason":"stop"}]}\r\n\r\n');
    res.end('data: {"usage":{"prompt_tokens":20,"completion_tokens":2},"timings":{"prompt_n":20,"prompt_ms":40,"predicted_n":2,"predicted_ms":10}}\n\ndata: [DONE]\n\n');
  }).listen(0, '127.0.0.1');
  t.after(() => s.close());
  await once(s, 'listening');
  const r = await completion(`http://127.0.0.1:${s.address().port}/v1`, 'm', 'hello', 64, 2000, 'test-only');
  assert.equal(route, '/v1/chat/completions');
  assert.equal(auth, 'Bearer test-only');
  assert.equal(body.max_tokens, 64);
  assert.equal(body.temperature, 0);
  assert.equal(body.reasoning_effort, 'none');
  assert.ok(body.stream_options.include_usage);
  assert.deepEqual([r.promptTokens, r.completionTokens, r.promptTokensPerSec, r.decodeTokensPerSec], [20, 2, 500, 200]);
  assert.equal(r.sawReasoning, false);
  assert.ok(r.totalMs >= r.ttftMs && r.ttftMs >= 0);
});

test('rejects truncated streams and does not follow redirects', async t => {
  const s = createServer((req, res) => {
    if (req.headers.authorization) {
      res.writeHead(302, { Location: 'https://example.invalid/' });
      res.end();
    } else {
      res.writeHead(200, { 'Content-Type': 'text/event-stream' });
      res.end('data: {"choices":[{"delta":{"content":"truncated"},"finish_reason":"stop"}]}\n\n');
    }
  }).listen(0, '127.0.0.1');
  t.after(() => s.close());
  await once(s, 'listening');
  const url = `http://127.0.0.1:${s.address().port}/v1`;
  await assert.rejects(completion(url, 'm', 'q', 64, 2000), /Incomplete SSE/);
  await assert.rejects(completion(url, 'm', 'q', 64, 2000, 'test-only'));
});

test('reports reasoning-only complete streams separately from broken SSE', async t => {
  const s = createServer((_, res) => {
    res.writeHead(200, { 'Content-Type': 'text/event-stream' });
    res.end('data: {"choices":[{"delta":{"reasoning_content":"thinking"},"finish_reason":"length"}]}\n\ndata: [DONE]\n\n');
  }).listen(0, '127.0.0.1');
  t.after(() => s.close());
  await once(s, 'listening');
  await assert.rejects(completion(`http://127.0.0.1:${s.address().port}/v1`, 'm', 'q', 64, 2000),
    /Complete SSE stream contained no visible answer.*reasoning text was returned.*reasoning_effort=none/);
});

test('withhold an advantage unless artifact, settings, requests and exact results align', () => {
  const req = { promptSha256: 'prompt', outputSha256: 'answer', promptTokens: 20, completionTokens: 5, ttftMs: 20, finishReason: 'stop', sawReasoning: false };
  const cap = {
    protocol: 2, reasoningEffort: 'none', ggufSha256: 'hash', hardware: { cpu: 'test' }, device: 'cpu',
    threads: 8, context: 4096, environment: 'isolated', concurrency: 1, maxTokens: 128, rounds: 1,
    engine: 'mistl', trials: [{ width: 1, tokensPerSec: 40, requests: [req] }],
  };
  const other = structuredClone(cap);
  other.engine = 'ollama';
  other.trials[0].tokensPerSec = 20;
  assert.equal(compare(cap, other)[0].mistlThroughputOverOllama, 2);
  other.trials[0].requests[0].completionTokens = 6;
  assert.equal(compare(cap, other)[0].mistlThroughputOverOllama, undefined);
  other.trials[0].requests[0].completionTokens = 5;
  other.trials[0].requests[0].outputSha256 = 'different';
  assert.equal(compare(cap, other)[0].mistlThroughputOverOllama, undefined);
  other.trials[0].requests[0].outputSha256 = 'answer';
  other.trials[0].requests[0].sawReasoning = true;
  assert.equal(compare(cap, other)[0].reasoningObserved, true);
  assert.equal(compare(cap, other)[0].mistlThroughputOverOllama, undefined);
  other.reasoningEffort = 'high';
  assert.throws(() => compare(cap, other), /identical artifact/);
  other.reasoningEffort = 'none';
  other.ggufSha256 = 'another';
  assert.throws(() => compare(cap, other), /identical artifact/);
});

test('capture CLI runs paired 1-way and 8-way batches and writes machine-readable JSON', async t => {
  const { spawn } = await import('node:child_process');
  let active = 0, peak = 0, requests = 0;
  const mock = createServer(async (req, res) => {
    for await (const _ of req) {} // Consume the request before measuring concurrency.
    requests++;
    peak = Math.max(peak, ++active);
    await new Promise(resolve => setTimeout(resolve, 60));
    res.writeHead(200, { 'Content-Type': 'text/event-stream' });
    res.end('data: {"choices":[{"delta":{"content":"answer"},"finish_reason":"stop"}]}\n\ndata: {"usage":{"prompt_tokens":20,"completion_tokens":2}}\n\ndata: [DONE]\n\n');
    active--;
  }).listen(0, '127.0.0.1');
  t.after(() => mock.close());
  await once(mock, 'listening');
  const cli = fileURLToPath(new URL('./bench-lm-ollama.mjs', import.meta.url));
  const fixture = fileURLToPath(import.meta.url);
  const child = spawn(process.execPath, [cli, 'capture', '--engine', 'mistl',
    '--url', `http://127.0.0.1:${mock.address().port}/v1`, '--model', 'fake', '--gguf',
    fixture, '--context', '4096', '--threads', '2', '--device', 'cpu',
    '--environment', 'mock-local-only', '--backend', 'mock', '--version', 'mock', '--rounds', '1']);
  let stdout = '', stderr = '';
  child.stdout.setEncoding('utf8').on('data', x => { stdout += x; });
  child.stderr.setEncoding('utf8').on('data', x => { stderr += x; });
  const [code] = await once(child, 'close');
  assert.equal(code, 0, stderr);
  const json = JSON.parse(stdout);
  assert.equal(json.protocol, 2);
  assert.equal(json.reasoningEffort, 'none');
  assert.match(json.ggufSha256, /^[a-f0-9]{64}$/);
  assert.deepEqual(json.trials.map(x => [x.width, x.firstRequest]), [[1, true], [1, false], [8, false]]);
  assert.equal(requests, 10);
  assert.equal(peak, 8);
  assert.ok(json.trials.every(x => x.tokensPerSec > 0));
  assert.equal(json.trials[0].requests[0].promptTokensPerSec, null);
});
