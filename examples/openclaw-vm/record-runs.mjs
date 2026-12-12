// Copies finished runs of one OpenClaw cron job into a small results ledger.
// Running it again, or twice at once, never adds a second row for the same
// scheduled occurrence. It uses no model and only reads OpenClaw's run history.
//
// Run it inside the VM: sudo /opt/openclaw/bin/openclaw-trial --record JOB_ID
import { execFileSync } from 'node:child_process';
import { DatabaseSync } from 'node:sqlite';

const CLI = '/opt/openclaw/app/node_modules/openclaw/openclaw.mjs';
const LEDGER = '/var/lib/openclaw/results.sqlite';
const PAGE = 50;

// A scheduled run ID ends in `cron-slot-v1.<base64url JSON [store, job, slotMs]>`.
// The slot stays the same if OpenClaw ever starts an occurrence twice, while the
// run ID does not. Manual runs, or a future ID format, fall back to the run ID.
function occurrence(entry) {
  const encoded = /:cron-slot-v1\.([\w-]+)$/.exec(entry.runId)?.[1];
  if (encoded) {
    try {
      const [, job, slotMs] = JSON.parse(Buffer.from(encoded, 'base64url').toString('utf8'));
      if (job === entry.jobId && Number.isSafeInteger(slotMs)) return `slot:${new Date(slotMs).toISOString()}`;
    } catch { /* use the run ID */ }
  }
  return `run:${entry.runId}`;
}

function history(job) {
  const entries = [];
  for (let offset = 0; ;) {
    const page = JSON.parse(execFileSync(process.execPath, [
      CLI, 'cron', 'runs', job, '--json', '--sort', 'asc', '--timeout', '120000',
      '--limit', String(PAGE), '--offset', String(offset),
    ], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'] }));
    entries.push(...page.entries);
    if (!page.hasMore) return entries;
    offset = page.nextOffset;
  }
}

const job = process.argv[2];
if (!job) {
  console.error('usage: record-runs.mjs JOB_ID');
  process.exit(2);
}

const entries = history(job);
const db = new DatabaseSync(LEDGER, { timeout: 10_000 });
db.exec(`CREATE TABLE IF NOT EXISTS results (
  job_id TEXT NOT NULL,
  occurrence TEXT NOT NULL,
  run_id TEXT NOT NULL,
  finished_at TEXT NOT NULL,
  output TEXT NOT NULL,
  PRIMARY KEY (job_id, occurrence)
)`);
const insert = db.prepare('INSERT OR IGNORE INTO results VALUES (?, ?, ?, ?, ?)');
const report = { history: entries.length, added: 0, already_recorded: 0, not_successful: 0 };
for (const entry of entries) {
  if (entry.completionStatus !== 'succeeded') {
    report.not_successful += 1; // interrupted or failed: it has no result to record
    continue;
  }
  const { changes } = insert.run(entry.jobId, occurrence(entry), entry.runId, new Date(entry.ts).toISOString(), entry.summary ?? '');
  report[changes ? 'added' : 'already_recorded'] += 1;
}
const rows = db.prepare('SELECT occurrence, finished_at, output FROM results WHERE job_id = ? ORDER BY occurrence').all(job);
db.close();
console.log(JSON.stringify({ ...report, results: rows }, null, 2));
