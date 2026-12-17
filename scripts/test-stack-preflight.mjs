import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const cli = fileURLToPath(new URL('./check-stack-preflight.mjs', import.meta.url));
const hash = bytes => createHash('sha256').update(bytes).digest('hex');
const git = (dir, ...args) => execFileSync('git', ['-C', dir, ...args], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
function repo(root, name, files) {
  const dir = join(root, name);
  mkdirSync(dir);
  git(dir, 'init', '-q');
  for (const [p, content] of Object.entries(files)) {
    mkdirSync(join(dir, p, '..'), { recursive: true });
    writeFileSync(join(dir, p), content);
  }
  git(dir, 'add', '.');
  git(dir, '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid', 'commit', '-qm', 'fixture');
  return [dir, git(dir, 'rev-parse', 'HEAD').trim()];
}
test('source and artifact checks detect wrong builds and tampered bytes', t => {
  const root = mkdtempSync(join(tmpdir(), 'mistl-stack-fixture-'));
  t.after(() => rmSync(root, { force: true, recursive: true }));
  const [lib, libRef] = repo(root, 'lib', { 'fake-lib': 'lib' });
  const [cons, consRef] = repo(root, 'cons', { 'fake-cons': 'consensus' });
  const [mistl, mistlRef] = repo(root, 'mistl', {
    '.env.example': `MISTLIB_REF=${libRef}\nMISTLIB_CONSENSUS_REF=${consRef}\n`,
    '.github/workflows/release.yml': `env:\n  MISTLIB_REF: ${libRef}\n  MISTLIB_CONSENSUS_REF: ${consRef}\n`,
    'crates/mistlm/Cargo.toml': '[package]\nname = "mistlm"\n',
  });
  const executable = 'fake executable, not run';
  const isoData = 'fake ISO, not bootable';
  const pins = `MISTL_VERSION=v1.0.0\nMISTL_URL=https://example.invalid/asset\nMISTL_SHA256=${hash(executable)}\nMISTL_COMMIT=${mistlRef}\nMISTLIB_COMMIT=${libRef}\nMISTLIB_CONSENSUS_COMMIT=${consRef}\n`;
  const [os] = repo(root, 'os', { 'inputs.env': pins });
  const run = (...args) => spawnSync(process.execPath, [cli, '--mistl-src', mistl, '--os-src', os, ...args],
    { cwd: root, encoding: 'utf8', timeout: 5000 });
  assert.equal(run().status, 0);
  const iso = join(root, 'test.iso'), exe = join(root, 'guest-mistl');
  writeFileSync(iso, isoData);
  writeFileSync(exe, executable);
  writeFileSync(join(root, 'sources.env'), pins);
  writeFileSync(join(root, 'SHA256SUMS'), `${hash(isoData)}  test.iso\n${hash(pins)}  sources.env\n`);
  const args = ['--mode', 'artifact', '--iso', iso, '--guest-mistl-bin', exe, '--mistlib-src', lib, '--consensus-src', cons];
  const good = run(...args);
  assert.equal(good.status, 0, good.stderr || good.stdout);
  assert.equal(JSON.parse(good.stdout).ok, true);
  writeFileSync(exe, 'different candidate');
  const bad = run(...args);
  assert.equal(bad.status, 1);
  assert.ok(JSON.parse(bad.stdout).checks.some(c => c.name === 'guest executable bytes == OS pin' && !c.passed));
  assert.equal(run('--mode', 'artifact', '--iso', iso).status, 2);
});
