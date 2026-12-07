// Offline checks for the report logic of scripts/test-web-host-e2e.mjs: stage
// order, failed trials kept with the stage they stopped at, timing stats,
// and redaction. No daemon, network or browser. Usage:
//   node scripts/test-web-host-e2e-report.mjs
import assert from 'node:assert/strict';
import { STAGES, finishTrial, newTrial, redact, runStage, summarize } from './web-host-e2e-report.mjs';

// A fake clock that advances by fixed steps on each read.
function clockOf(steps) {
  let t = 0;
  let i = 0;
  return () => {
    const now = t;
    t += steps[i++ % steps.length];
    return now;
  };
}

async function passAll(trial, clock, metricsFor = () => undefined) {
  for (const name of STAGES) {
    await runStage(trial, name, async () => {
      const metrics = metricsFor(name);
      return metrics ? { metrics } : undefined;
    }, { clock });
  }
  return finishTrial(trial, 0);
}

let checks = 0;
const check = async (name, fn) => {
  await fn();
  checks++;
  console.log(`ok - ${name}`);
};

await check('stage list starts with setup and ends offline', () => {
  assert.equal(STAGES[0], 'daemons_up');
  assert.equal(STAGES.at(-1), 'c_offline_files_match');
  assert.ok(STAGES.indexOf('a_stop') < STAGES.indexOf('c_record'), 'A stops before C asks for the site');
  assert.ok(STAGES.indexOf('b_stop') < STAGES.indexOf('c_offline_restart'));
  assert.equal(new Set(STAGES).size, STAGES.length);
});

await check('a passing trial records every stage and its metrics', async () => {
  const trial = await passAll(newTrial(1, 0), clockOf([10]), name =>
    name === 'b_record' ? { record_ms: 1234.4, ignored: 'x' } : undefined);
  assert.equal(trial.ok, true);
  assert.equal(trial.failed_stage, null);
  assert.deepEqual(trial.not_run, []);
  assert.equal(trial.stages.length, STAGES.length);
  const record = trial.stages.find(s => s.name === 'b_record');
  assert.deepEqual(record.metrics, { record_ms: 1234 });
  assert.equal(record.ms, 10);
});

await check('a failing stage stops the trial and is kept with its error', async () => {
  const trial = newTrial(2, 0);
  const clock = clockOf([5]);
  await runStage(trial, 'daemons_up', async () => ({ ports: 3 }), { clock });
  await assert.rejects(
    runStage(trial, 'network_on', async () => {
      throw new Error('timed out; dashboard http://127.0.0.1:1234/?token=abc and peer 203.0.113.9');
    }, { clock }),
    /timed out/,
  );
  await assert.rejects(runStage(trial, 'a_publish', async () => {}, { clock }), /already failed/);
  finishTrial(trial, 0);
  assert.equal(trial.ok, false);
  assert.equal(trial.failed_stage, 'network_on');
  assert.equal(trial.error, 'timed out; dashboard http://127.0.0.1:1234/?token=*** and peer <ip>');
  assert.deepEqual(trial.stages[0].data, { ports: 3 });
  assert.equal(trial.stages[1].ok, false);
  assert.deepEqual(trial.not_run, STAGES.slice(2));
});

await check('a trial that stopped early without an error is not a pass', () => {
  const trial = newTrial(3, 0);
  trial.stages.push({ name: 'daemons_up', ok: true, ms: 1 });
  finishTrial(trial, 0);
  assert.equal(trial.ok, false);
  assert.equal(trial.failed_stage, 'network_on');
  assert.match(trial.error, /stopped before/);
});

await check('unknown stage names are rejected', async () => {
  await assert.rejects(runStage(newTrial(4, 0), 'nope', async () => {}), /unknown stage/);
});

await check('summary keeps failed trials and computes stats from passed stages only', async () => {
  const good1 = await passAll(newTrial(1, 0), clockOf([100]), n => (n === 'c_install' ? { install_ms: 300 } : undefined));
  const good2 = await passAll(newTrial(2, 0), clockOf([200]), n => (n === 'c_install' ? { install_ms: 500 } : undefined));
  const bad = newTrial(3, 0);
  const clock = clockOf([50]);
  for (const name of STAGES.slice(0, STAGES.indexOf('c_install'))) {
    await runStage(bad, name, async () => {}, { clock });
  }
  await assert.rejects(runStage(bad, 'c_install', async () => { throw new Error('install failed'); }, { clock }));
  finishTrial(bad, 0);

  const report = summarize([good1, bad, good2], { scope: 'one machine' });
  assert.equal(report.scope, 'one machine');
  assert.deepEqual(report.totals, { trials: 3, passed: 2, failed: 1 });
  assert.deepEqual(report.failed_at, { c_install: 1 });
  assert.equal(report.trials.length, 3);
  assert.equal(report.trials[1].failed_stage, 'c_install');
  // The failed c_install is not a timing sample; its earlier stages are.
  assert.deepEqual(report.timings_ms['c_install.ms'], { n: 2, min: 100, median: 150, max: 200 });
  assert.deepEqual(report.timings_ms['c_install.install_ms'], { n: 2, min: 300, median: 400, max: 500 });
  assert.deepEqual(report.timings_ms['daemons_up.ms'], { n: 3, min: 50, median: 100, max: 200 });
  assert.deepEqual(report.stages, STAGES);
  assert.doesNotThrow(() => JSON.parse(JSON.stringify(report)));
});

await check('an empty run still produces a report', () => {
  const report = summarize([]);
  assert.deepEqual(report.totals, { trials: 0, passed: 0, failed: 0 });
  assert.deepEqual(report.timings_ms, {});
});

await check('redaction hides tokens, addresses and the temp root, and keeps loopback', () => {
  assert.equal(redact('GET /login?token=s3cr3t&x=1'), 'GET /login?token=***&x=1');
  assert.equal(redact('peer 198.51.100.7:443 via 127.0.0.1:6490'), 'peer <ip>:443 via 127.0.0.1:6490');
  assert.equal(redact('to fe80::1c2:3ff:fe4:5 and ::1'), 'to <ip> and ::1');
  assert.equal(redact('2001:db8:0:0:0:0:2:1 down'), '<ip> down');
  assert.equal(redact('at 12:34:56, version 1.2.3'), 'at 12:34:56, version 1.2.3');
  assert.equal(redact('web_host::gateway failed'), 'web_host::gateway failed');
  assert.equal(redact('/tmp/mistl-web-e2e-x/dev/web-a failed', { tempRoot: '/tmp/mistl-web-e2e-x' }), '<tmp>/dev/web-a failed');
});

console.log(`${checks} checks passed`);
