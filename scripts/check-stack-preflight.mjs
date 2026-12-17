#!/usr/bin/env node
// No downloads, virtual machines, mounts, executable imports, or disk writes.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { createReadStream, readFileSync, statSync } from 'node:fs';
import { basename, dirname, join, resolve } from 'node:path';
import { parseArgs } from 'node:util';

const keys = ['MISTL_VERSION', 'MISTL_URL', 'MISTL_SHA256', 'MISTL_COMMIT', 'MISTLIB_COMMIT', 'MISTLIB_CONSENSUS_COMMIT'];
const SHAS = /^[0-9a-f]{40}$/;
const DIGEST = /^[0-9a-f]{64}$/;
const hashString = text => createHash('sha256').update(text).digest('hex');
const git = (dir, ...args) => execFileSync('git', ['--no-optional-locks', '-C', dir, ...args],
  { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
function file(path, limit = Infinity) {
  if (!path || !statSync(path).isFile() || statSync(path).size > limit) throw new Error('Expected a regular file within the size limit.');
  return path;
}
const read = path => readFileSync(file(path, 2_000_000), 'utf8');
async function sha256(path) {
  const h = createHash('sha256');
  for await (const chunk of createReadStream(file(path))) h.update(chunk);
  return h.digest('hex');
}
function envValue(text, key, yml = false) {
  const pattern = yml
    ? new RegExp(`^  ${key}:\\s*([0-9a-f]+)\\s*$`, 'gm')
    : new RegExp(`^[ \\t]*${key}[ \\t]*=[ \\t]*([^\\r\\n# ]+)[ \\t]*$`, 'gm');
  const matches = [...text.matchAll(pattern)];
  if (matches.length !== 1) throw new Error(`Expected exactly one literal ${key} pin.`);
  return matches[0][1];
}
const head = dir => git(dir, 'rev-parse', '--verify', 'HEAD').trim();
const fromHead = (dir, path) => git(dir, 'show', `HEAD:${path}`);
const clean = dir => !git(dir, 'status', '--porcelain', '--untracked-files=no').trim();
const values = txt => Object.fromEntries(keys.map(k => [k, envValue(txt, k)]));
function expectedHash(sums, name) {
  const matches = sums.split(/\r?\n/).flatMap(line => {
    const m = /^([0-9a-f]{64}) [ *](.+)$/.exec(line);
    return m?.[2] === name ? [m[1]] : [];
  });
  if (matches.length !== 1) throw new Error(`Expected exactly one checksum entry for ${name}.`);
  return matches[0];
}
async function main() {
  const { values: a } = parseArgs({ options: Object.fromEntries([
    'profile', 'mode', 'mistl-src', 'mistlib-src', 'consensus-src', 'os-src', 'os-inputs',
    'os-ref', 'os-inputs-blob', 'iso', 'guest-mistl-bin',
  ].map(k => [k, { type: 'string' }])) });
  const profile = a.profile ?? 'candidate';
  const mode = a.mode ?? 'source';
  if (!['stock', 'candidate'].includes(profile) || !['source', 'artifact'].includes(mode) ||
      !a['mistl-src'] || Boolean(a['os-src']) === Boolean(a['os-inputs'])) {
    throw new Error('Provide --mistl-src and --os-src or an authenticated --os-inputs snapshot. See docs/stack-preflight.md.');
  }
  const src = a['mistl-src'];
  const osRef = a['os-src'] ? head(a['os-src']) : a['os-ref'];
  if (!SHAS.test(osRef ?? '')) throw new Error('OS snapshot requires a full --os-ref.');
  const osText = a['os-src'] ? fromHead(a['os-src'], 'inputs.env') : read(a['os-inputs']);
  const osInputsBlob = createHash('sha1').update(`blob ${Buffer.byteLength(osText)}\0`).update(osText).digest('hex');
  if (!a['os-src'] && (!SHAS.test(a['os-inputs-blob'] ?? '') || osInputsBlob !== a['os-inputs-blob'])) {
    throw new Error('OS inputs.env does not match its pinned connector/Git blob SHA.');
  }
  const pinned = values(osText);
  const workflow = fromHead(src, '.github/workflows/release.yml');
  const template = fromHead(src, '.env.example');
  const sourceRef = head(src);
  const localMistLib = envValue(template, 'MISTLIB_REF');
  const releaseMistLib = envValue(workflow, 'MISTLIB_REF', true);
  const localConsensus = envValue(template, 'MISTLIB_CONSENSUS_REF');
  const releaseConsensus = envValue(workflow, 'MISTLIB_CONSENSUS_REF', true);
  let lmSource = false;
  try { fromHead(src, 'crates/mistlm/Cargo.toml'); lmSource = true; } catch {}
  const checks = [];
  const check = (name, expected, actual) => checks.push({ name, expected, actual, passed: expected === actual });
  for (const key of keys.filter(k => k.endsWith('COMMIT'))) check(key + ' is immutable', true, SHAS.test(pinned[key]));
  check('MISTL executable pin is a digest', true, DIGEST.test(pinned.MISTL_SHA256));
  check('MISTL source == OS build pin', pinned.MISTL_COMMIT, sourceRef);
  check('release MistLib == OS build pin', pinned.MISTLIB_COMMIT, releaseMistLib);
  check('release consensus == OS build pin', pinned.MISTLIB_CONSENSUS_COMMIT, releaseConsensus);
  if (profile === 'candidate') check('selected MISTL source contains LM', true, lmSource);
  for (const [label, dir, expected] of [
    ['MistLib checkout', a['mistlib-src'], releaseMistLib],
    ['consensus checkout', a['consensus-src'], releaseConsensus],
  ]) {
    if (dir || mode === 'artifact') check(label + ' matches release pin', expected, dir ? head(dir) : null);
    if (dir) check(label + ' contains no tracked changes', true, clean(dir));
  }
  check('MISTL checkout contains no tracked changes', true, clean(src));
  if (a['os-src']) check('OS checkout contains no tracked changes', true, clean(a['os-src']));

  if (mode === 'artifact') {
    if (!a.iso || !a['guest-mistl-bin'] || !a.iso.endsWith('.iso')) {
      throw new Error('Artifact mode requires --iso and --guest-mistl-bin (copy of the VM executable).');
    }
    const dir = dirname(resolve(a.iso));
    const sums = read(join(dir, 'SHA256SUMS'));
    const sources = join(dir, 'sources.env');
    const built = values(read(sources));
    check('ISO checksum', expectedHash(sums, basename(a.iso)), await sha256(a.iso));
    check('ISO sources.env checksum', expectedHash(sums, 'sources.env'), await sha256(sources));
    for (const k of keys) {
      if (k === 'MISTL_URL') check('ISO sources.env MISTL_URL (SHA-256)', hashString(pinned[k]), hashString(built[k]));
      else check(`ISO sources.env ${k}`, pinned[k], built[k]);
    }
    check('guest executable bytes == OS pin', pinned.MISTL_SHA256, await sha256(a['guest-mistl-bin']));
  }
  const ok = checks.every(c => c.passed);
  console.log(JSON.stringify({ mode, profile, osRef, osInputsBlob, sourceRef, pinned: { ...pinned, MISTL_URL: undefined, MISTL_URL_SHA256: hashString(pinned.MISTL_URL) },
    releaseInputs: { mistlib: releaseMistLib, consensus: releaseConsensus },
    localTemplateInputs: { mistlib: localMistLib, consensus: localConsensus },
    limitations: [
      ...(!a['os-src'] ? ['OS snapshot provenance is caller-supplied; only its blob hash is checked locally.'] : []),
      ...(mode === 'source' ? ['Source-concordance only: ISO and guest executable not inspected.'] : []),
      'No build, MISTL executable, VM, signature verification, P2P communication or workload was run.',
    ], checks, ok }, null, 2));
  process.exitCode = ok ? 0 : 1;
}
main().catch(e => { console.error(e.message); process.exitCode = 2; });
