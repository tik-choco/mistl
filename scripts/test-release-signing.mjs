#!/usr/bin/env node
// Sign and check made-up releases with throwaway keys: a wrong key setting must
// stop a normal release, and a declared transitional release must pass.
// Offline. Needs sh, minisign and OpenSSL 3.5. See docs/release-signing.md.
//
// --updater: also compile the updater with such keys embedded and offer it a
// good release and several bad ones. Needs the Rust build set up; takes minutes.
import { execFileSync, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  copyFileSync, cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const args = process.argv.slice(2);
if (args.some((arg) => arg !== '--updater')) {
  console.error('Usage: node scripts/test-release-signing.mjs [--updater]');
  process.exit(2);
}

const scripts = path.dirname(fileURLToPath(import.meta.url));
const root = mkdtempSync(path.join(tmpdir(), 'mistl-release-signing-'));
const PASSWORD = 'dummy';
const VERSION = '2.0.0';
const base = { PATH: process.env.PATH, HOME: root, TMPDIR: root, PW: PASSWORD };

function makeKeys(name) {
  const file = (suffix) => path.join(root, `${name}${suffix}`);
  execFileSync('minisign', ['-G', '-p', file('.pub'), '-s', file('.key')], {
    env: base, input: `${PASSWORD}\n${PASSWORD}\n`, stdio: ['pipe', 'ignore', 'inherit'],
  });
  execFileSync('openssl', ['genpkey', '-algorithm', 'SLH-DSA-SHA2-192s', '-aes256',
    '-pass', 'env:PW', '-out', file('-slhdsa.key')], { env: base });
  const der = execFileSync('openssl', ['pkey', '-in', file('-slhdsa.key'), '-passin', 'env:PW',
    '-pubout', '-outform', 'DER'], { env: base });
  return {
    minisignFile: readFileSync(file('.pub'), 'utf8'),
    minisign: readFileSync(file('.pub'), 'utf8').trim().split('\n').at(-1),
    slhdsa: der.subarray(-48).toString('base64'),
    secrets: {
      MINISIGN_SECRET_KEY: readFileSync(file('.key'), 'utf8'), MINISIGN_PASSWORD: PASSWORD,
      SLHDSA_SECRET_KEY: readFileSync(file('-slhdsa.key'), 'utf8'), SLHDSA_PASSWORD: PASSWORD,
    },
  };
}

const sh = (script, dir, version, env) => {
  const run = spawnSync('sh', [path.join(scripts, script), dir, version], {
    env: { ...base, ...env }, encoding: 'utf8',
  });
  return { ok: run.status === 0, text: run.stdout + run.stderr };
};

/**
 * Build the unit tests with the keys of `a` compiled in, sign made-up releases
 * for this machine with sign-release.sh, and let the updater code in that
 * build judge them (`offered_releases` in src/update/signature.rs).
 */
function testUpdater(a, b, pinned) {
  const cwd = path.dirname(scripts);
  const target = /^host: (.+)$/m.exec(execFileSync('rustc', ['-vV'], { cwd, encoding: 'utf8' }))[1];
  const exe = target.includes('windows') ? '.exe' : '';
  const env = { ...process.env, ...pinned };
  console.log('building the updater with throwaway keys...');
  const built = execFileSync('cargo', ['test', '--locked', '-p', 'mistl', '--bin', 'mistl', '--no-run',
    '--message-format=json'], { cwd, env, encoding: 'utf8', maxBuffer: 1 << 28, stdio: ['ignore', 'pipe', 'inherit'] })
    .split('\n').filter((line) => line.startsWith('{')).map((line) => JSON.parse(line))
    .findLast((message) => message.executable && message.target.name === 'mistl').executable;

  /** A release with an archive and a raw binary, signed like the release job does. */
  const release = (name, version, secrets, body = `dummy binary ${version}`) => {
    const dir = path.join(root, `updater-${name}`);
    mkdirSync(dir);
    const raw = `mistl-v${version}-${target}`;
    const inner = `mistl${exe}`;
    writeFileSync(path.join(dir, raw + exe), body);
    if (!exe) {
      writeFileSync(path.join(root, inner), body);
      execFileSync('tar', ['czf', path.join(dir, `${raw}.tar.gz`), '-C', root, inner]);
    }
    const sums = readdirSync(dir).sort().map((file) =>
      `${createHash('sha256').update(readFileSync(path.join(dir, file))).digest('hex')}  ${file}\n`);
    writeFileSync(path.join(dir, 'SHA256SUMS.txt'), sums.join(''));
    const run = sh('sign-release.sh', dir, version, secrets);
    if (!run.ok) throw new Error(`signing ${name} failed: ${run.text}`);
    return dir;
  };

  // The real program file as the release binary: the check before publishing
  // has to find the keys that the compiler put there.
  const real = release('real', '2.0.0', a.secrets, readFileSync(built));
  const found = sh('verify-release.sh', real, '2.0.0', pinned);
  if (!found.ok) throw new Error(`keys not found in the built program: ${found.text}`);

  const good = release('good', '2.0.0', a.secrets);
  const other = release('other', '2.0.0', b.secrets);
  const old = release('old', '1.0.0', a.secrets);
  /** The good release with files replaced, or removed (null). */
  const altered = (name, files) => {
    const dir = path.join(root, `updater-${name}`);
    cpSync(good, dir, { recursive: true });
    for (const [file, from] of Object.entries(files)) {
      if (from === null) rmSync(path.join(dir, file));
      else copyFileSync(path.join(from, file), path.join(dir, file));
    }
    return dir;
  };
  const [minisig, slhdsa] = ['SHA256SUMS.txt.minisig', 'SHA256SUMS.txt.slhdsa'];
  const raw = `mistl-v2.0.0-${target}${exe}`;
  const swapped = altered('swapped', {});
  writeFileSync(path.join(swapped, raw), 'something else');
  rmSync(path.join(swapped, `mistl-v2.0.0-${target}.tar.gz`), { force: true });

  // `version` is the one offered to an install of 1.5.0; `want` as in check().
  const badMinisign = 'signature check failed';
  const badSlhdsa = 'check failed: SLH-DSA';
  const cases = [
    ['both signatures', good, '2.0.0', null],
    ['no signature', altered('unsigned', { [minisig]: null, [slhdsa]: null }), '2.0.0', 'unsigned release'],
    ['only the minisign signature', altered('no-slhdsa', { [slhdsa]: null }), '2.0.0', 'half-signed release'],
    ['only the SLH-DSA signature', altered('no-minisig', { [minisig]: null }), '2.0.0', 'unsigned release'],
    ['minisign right, SLH-DSA by another key', altered('b-slhdsa', { [slhdsa]: other }), '2.0.0', badSlhdsa],
    ['SLH-DSA right, minisign by another key', altered('b-minisig', { [minisig]: other }), '2.0.0', badMinisign],
    ['both signatures by other keys', other, '2.0.0', badMinisign],
    ['minisign right, SLH-DSA of an older release', altered('old-slhdsa', { [slhdsa]: old }), '2.0.0', badSlhdsa],
    ['correctly signed, but older', old, '1.0.0', 'not newer'],
    ['older release under a newer number', old, '2.0.0', 'no entry for'],
    ['correctly signed, but the binary was replaced', swapped, '2.0.0', 'sha256 mismatch'],
  ].map(([title, dir, version, want]) => ({ title, dir, version, want }));
  const list = path.join(root, 'updater.json');
  writeFileSync(list, JSON.stringify({ keys: [a.minisign, a.slhdsa], installed: '1.5.0', cases }));
  const run = spawnSync(built, ['--ignored', '--exact', '--nocapture', 'update::signature::tests::offered_releases'], {
    cwd, env: { ...process.env, MISTL_TEST_RELEASES: list }, encoding: 'utf8',
  });
  const lines = (run.stdout ?? '').split('\n').filter((line) => /^(ok  |FAIL) /.test(line));
  console.log(lines.join('\n'));
  count += cases.length;
  const passed = lines.filter((line) => line.startsWith('ok')).length;
  failures += cases.length - passed;
  if (run.status !== 0 || passed !== cases.length) {
    console.log(run.stdout + run.stderr);
    failures ||= 1;
  }
}

let failures = 0;
let count = 0;
try {
  const a = makeKeys('a');
  const b = makeKeys('b');
  const sums = `${'0'.repeat(64)}  mistl-v${VERSION}-dummy\n`;

  // sign-release.sh accepts either key set: it cannot tell which is right.
  const signed = {};
  for (const [name, keys] of Object.entries({ a, b })) {
    const dir = path.join(root, `signed-${name}`);
    mkdirSync(dir);
    writeFileSync(path.join(dir, 'SHA256SUMS.txt'), sums);
    const run = sh('sign-release.sh', dir, VERSION, {
      ...keys.secrets, MISTL_RELEASE_SLHDSA_PUBKEY: a.slhdsa,
    });
    if (!run.ok) throw new Error(`signing with ${name} failed: ${run.text}`);
    signed[name] = dir;
  }

  const pin = (minisign, slhdsa) => ({
    ...(minisign && { MISTL_RELEASE_PUBKEY: minisign }),
    ...(slhdsa && { MISTL_RELEASE_SLHDSA_PUBKEY: slhdsa }),
  });
  const moving = (old, version = VERSION) => ({
    MISTL_RELEASE_TRANSITION_VERSION: version,
    ...(old.minisign && { MISTL_RELEASE_OLD_PUBKEY: old.minisign }),
    ...(old.slhdsa && { MISTL_RELEASE_OLD_SLHDSA_PUBKEY: old.slhdsa }),
  });
  /**
   * `by`: who made the minisign and the SLH-DSA signature ('-' for none).
   * `want`: null when the release may go out, else part of the error.
   * `built`: the keys in the binaries when they are not those in `env`.
   */
  const check = (title, by, env, want, { version = VERSION, built = env, files } = {}) => {
    const dir = path.join(root, `case-${++count}`);
    mkdirSync(dir);
    writeFileSync(path.join(dir, 'SHA256SUMS.txt'), sums);
    for (const [index, suffix] of ['minisig', 'slhdsa'].entries()) {
      if (by[index] === '-') continue;
      copyFileSync(path.join(signed[by[index]], `SHA256SUMS.txt.${suffix}`),
        path.join(dir, `SHA256SUMS.txt.${suffix}`));
    }
    const embedded = `\0dummy\0${built.MISTL_RELEASE_PUBKEY ?? ''}${built.MISTL_RELEASE_SLHDSA_PUBKEY ?? ''}\0`;
    for (const [name, body] of Object.entries(files ?? {
      [`mistl-v${version}-x86_64-unknown-linux-gnu`]: embedded,
      [`mistl-v${version}-x86_64-pc-windows-msvc.exe`]: embedded,
      [`mistl-v${version}-x86_64-unknown-linux-gnu.tar.gz`]: 'packed',
    })) writeFileSync(path.join(dir, name), body);
    const run = sh('verify-release.sh', dir, version, env);
    const good = want === null ? run.ok : !run.ok && run.text.includes(want);
    if (!good) failures += 1;
    console.log(`${good ? 'ok  ' : 'FAIL'} ${want === null ? 'publish' : 'refuse '} ${title}`);
    if (!good) console.log(run.text);
  };

  /** The build step: `want` is what it passes on, or part of the error. */
  const embed = (title, env, want) => {
    const file = path.join(root, `env-${++count}`);
    writeFileSync(file, '');
    const run = sh('embed-release-keys.sh', '', '', { ...env, GITHUB_ENV: file });
    const passed = readFileSync(file, 'utf8');
    const good = typeof want === 'string'
      ? !run.ok && run.text.includes(want) && passed === ''
      : run.ok && passed === Object.entries(want).map(([key, value]) => `${key}=${value}\n`).join('');
    if (!good) failures += 1;
    console.log(`${good ? 'ok  ' : 'FAIL'} ${typeof want === 'string' ? 'refuse ' : 'build  '} ${title}`);
    if (!good) console.log(run.text + passed);
  };

  const A = pin(a.minisign, a.slhdsa);
  const B = pin(b.minisign, b.slhdsa);
  const wrong = (scheme) => `${scheme} signature is not from the key embedded`;
  const notOld = (scheme) => `${scheme} signature is not from the OLD key`;

  embed('embed: no keys', { MISTL_RELEASE_PUBKEY: '', MISTL_RELEASE_SLHDSA_PUBKEY: '' }, {});
  embed('embed: minisign only', pin(a.minisign), pin(a.minisign));
  embed('embed: both keys', A, A);
  embed('embed: whole minisign.pub file, Windows line ends', pin(a.minisignFile.replaceAll('\n', '\r\n'), `${a.slhdsa}\n`), A);
  embed('embed: SLH-DSA key alone', pin(null, a.slhdsa), 'needs MISTL_RELEASE_PUBKEY');
  embed('embed: a secret key instead', pin(a.secrets.MINISIGN_SECRET_KEY), 'not a minisign public key');
  embed('embed: the keys swapped', pin(a.slhdsa, a.minisign), 'not a minisign public key');
  embed('embed: cut SLH-DSA key', pin(a.minisign, a.slhdsa.slice(1)), 'not an SLH-DSA-SHA2-192s public key');

  // Set, but without a key in it: must not pass for "no key".
  const comment = a.minisignFile.split('\n')[0];
  for (const [what, blank] of Object.entries({
    blanks: ' \t ', 'a line end': '\n', 'a comment': comment, 'a comment and blank lines': `\r\n${comment}\r\n \r\n`,
  })) {
    const noKey = (name) => `${name} is set but contains no key`;
    const [first, second] = ['MISTL_RELEASE_PUBKEY', 'MISTL_RELEASE_SLHDSA_PUBKEY'];
    embed(`embed: only ${what} for minisign`, pin(blank), noKey(first));
    embed(`embed: only ${what} for SLH-DSA`, pin(a.minisign, blank), noKey(second));
    embed(`embed: only ${what} for SLH-DSA, no minisign key`, pin(null, blank), noKey(second));
    check(`normal: only ${what} for minisign`, '--', pin(blank), noKey(first), { built: {} });
    check(`normal: only ${what} for SLH-DSA`, 'a-', pin(a.minisign, blank), noKey(second));
    check(`rotation declared, only ${what} for the old minisign key`, 'aa',
      { ...pin(a.minisign, b.slhdsa), ...moving({ minisign: blank, slhdsa: a.slhdsa }) }, noKey('MISTL_RELEASE_OLD_PUBKEY'));
    check(`rotation declared, only ${what} for the old SLH-DSA key`, 'aa',
      { ...pin(b.minisign, a.slhdsa), ...moving({ minisign: a.minisign, slhdsa: blank }) }, noKey('MISTL_RELEASE_OLD_SLHDSA_PUBKEY'));
  }

  check('normal: both keys match', 'aa', A, null);
  check('normal: whole minisign.pub file as the setting', 'aa', { ...A, MISTL_RELEASE_PUBKEY: a.minisignFile }, null);
  check('normal: no keys at all, as today', '--', {}, null);
  check('normal: minisign only', 'a-', pin(a.minisign), null);
  check('normal: SLH-DSA signed before its key is embedded', 'aa', pin(a.minisign), null);
  check('normal: signed before any key is embedded', 'aa', {}, null);
  check('normal: another minisign key', 'ba', A, wrong('minisign'));
  check('normal: another minisign key, minisign only', 'b-', pin(a.minisign), wrong('minisign'));
  check('normal: another SLH-DSA key', 'ab', A, wrong('SLH-DSA'));
  check('normal: both keys differ', 'bb', A, wrong('minisign'));
  check('normal: no minisign signature', '-a', A, 'no SHA256SUMS.txt.minisig');
  check('normal: no SLH-DSA signature', 'a-', A, 'no SHA256SUMS.txt.slhdsa');
  check('normal: embedded minisign key but nothing signed', '--', pin(a.minisign), 'no SHA256SUMS.txt.minisig');
  check('normal: SLH-DSA key alone', 'aa', pin(null, a.slhdsa), 'needs MISTL_RELEASE_PUBKEY');
  check('normal: broken SLH-DSA key', 'aa', pin(a.minisign, 'dummy'), 'not 64 base64');
  check('normal: one binary built with another key', 'aa', A, 'does not embed', { built: pin(a.minisign, b.slhdsa) });
  check('normal: built before the keys were set', 'aa', A, 'does not embed', { built: {} });
  check('normal: no binary', 'aa', A, 'no mistl-v2.0.0 binary', { files: {} });

  // a is the old key set, b the new one.
  check('rotation of both, declared', 'aa', { ...B, ...moving(a) }, null);
  check('rotation of both, declared with v', 'aa', { ...B, ...moving(a, `v${VERSION}`) }, null);
  check('rotation of minisign only, declared', 'aa', { ...pin(b.minisign, a.slhdsa), ...moving({ minisign: a.minisign }) }, null);
  check('rotation of SLH-DSA only, declared', 'aa', { ...pin(a.minisign, b.slhdsa), ...moving({ slhdsa: a.slhdsa }) }, null);
  check('rotation of both, not declared', 'aa', B, wrong('minisign'));
  check('rotation of SLH-DSA, not declared', 'aa', pin(a.minisign, b.slhdsa), wrong('SLH-DSA'));
  check('rotation of both, only minisign declared', 'aa', { ...B, ...moving({ minisign: a.minisign }) }, wrong('SLH-DSA'));
  check('rotation declared, already signed with the new keys', 'bb', { ...B, ...moving(a) }, notOld('minisign'));
  check('rotation declared, SLH-DSA already signed with the new key', 'ab', { ...B, ...moving(a) }, notOld('SLH-DSA'));
  check('rotation declared without an old key', 'aa', { ...B, ...moving({}) }, 'set MISTL_RELEASE_OLD_PUBKEY');
  check('rotation declared, old key still embedded', 'aa', { ...A, ...moving(a) }, 'must be the new minisign key');
  check('rotation declared for a prerelease', 'aa', { ...B, ...moving(a, '2.0.0-beta.1') }, 'is a prerelease', { version: '2.0.0-beta.1' });
  check('rotation declared, old binaries', 'aa', { ...B, ...moving(a) }, 'does not embed', { built: A });
  check('after the rotation, new keys, declaration left over', 'bb', { ...B, ...moving(a, '1.9.0') }, null);
  check('after the rotation, still signed with the old keys', 'aa', { ...B, ...moving(a, '1.9.0') }, wrong('minisign'));
  check('leaked key: both switched at once, no transition', 'bb', B, null);

  if (args.includes('--updater')) testUpdater(a, b, A);
} finally {
  rmSync(root, { recursive: true, force: true });
}
if (existsSync(root)) throw new Error('scratch directory left behind');
console.log(`${count - failures} of ${count} cases as expected`);
process.exit(failures === 0 ? 0 : 1);
