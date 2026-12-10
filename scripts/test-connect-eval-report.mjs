// Offline check of the connection evaluation's stats and report code.
import assert from 'node:assert/strict';
import { METRICS, NOT_EXECUTED, stats, summarize, messageSummary, parseSs, externalOf, isLocalOnly, hostOf, formatMarkdown } from './connect-eval-report.mjs';

assert.deepEqual(stats([]), { count: 0, min: null, median: null, p95: null, max: null });
assert.deepEqual(stats([3, 1, 2]), { count: 3, min: 1, median: 2, p95: 3, max: 3 });
assert.equal(stats([4, 1, 2, 3]).median, 2.5);
assert.equal(stats(Array.from({ length: 100 }, (_, i) => i + 1)).p95, 95);

const metrics = summarize([
  { metric: 'first_connect', ok: true, secs: 2 },
  { metric: 'first_connect', ok: false },
]);
assert.equal(metrics.first_connect.success, 1);
assert.equal(metrics.first_connect.total, 2);
assert.equal(metrics.first_connect.secs.max, 2);

const messages = messageSummary([{ delivered: true, latency_secs: 0.2 }, { delivered: false }]);
assert.equal(messages.lost, 1);
assert.equal(messages.latency_secs.median, 0.2);

for (const h of ['127.0.0.1', '127.9.9.9', '::1', '::ffff:127.0.0.1', '0.0.0.0', '*', '::']) assert.ok(isLocalOnly(h), h);
for (const h of ['192.168.1.2', '8.8.8.8', 'fe80::1', '::ffff:10.0.0.1']) assert.ok(!isLocalOnly(h), h);
assert.ok(isLocalOnly('192.168.1.2', new Set(['192.168.1.2'])), 'own interface address');
assert.equal(hostOf('[::ffff:127.0.0.1]:80'), '::ffff:127.0.0.1');
assert.equal(hostOf('[fe80::1]%eth0:80'), 'fe80::1');

const ss = [
  'tcp ESTAB 0 0 127.0.0.1:5000 127.0.0.1:6000 users:(("mistl",pid=10,fd=3))',
  'tcp ESTAB 0 0 10.0.0.2:5001 1.2.3.4:443 users:(("mistl",pid=10,fd=4))',
  'udp UNCONN 0 0 0.0.0.0:5002 0.0.0.0:* users:(("mistl",pid=10,fd=5))',
  'tcp ESTAB 0 0 10.0.0.2:5003 5.6.7.8:443 users:(("other",pid=100,fd=3))',
].join('\n');
const sockets = parseSs(ss, new Set([10]));
assert.equal(sockets.length, 3);
assert.deepEqual(externalOf(sockets).map(s => s.peer), ['1.2.3.4:443']);

const markdown = formatMarkdown({
  environment: {}, topology: 'loopback', options: { trials: 1, messages: 1, timeout: 1 },
  metrics, messages, failures: [{ trial: 1, phase: 'sigkill', reason: 'timeout' }],
  isolation: { performed: true, passed: false, samples: 1, sockets_seen: 3, external_connections: [{ peer: '1.2.3.4:443' }] },
  not_executed: NOT_EXECUTED,
});
for (const [, label] of METRICS) assert.ok(markdown.includes(label), label);
assert.match(markdown, /Isolation check: FAIL/);
assert.match(markdown, /trial 1, sigkill: timeout/);
assert.match(markdown, /mixed SDK versions/);
console.log('connect-eval report: OK');
